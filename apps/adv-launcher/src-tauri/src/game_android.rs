//! Android game ownership on the activity's UI thread (AND-APP-13).
//!
//! Tauri commands run elsewhere and tao's event loop has its own thread, so
//! commands reach the UI thread through Wry's JNI pipe. The JNI callbacks in
//! `android.rs` already run there.
use crate::android;
pub use crate::play::Playback;
use adv_shell::{Session, window::GameView, window::TouchAction};
use ndk_sys::ANativeWindow;
use std::{cell::RefCell, ptr::NonNull, rc::Rc};
use tauri::{Manager, WebviewWindow};

thread_local! {
    static HOST: RefCell<Host> = RefCell::new(Host::default());
}

#[derive(Default)]
struct Host {
    surface: Option<Surface>,
    view: Option<Rc<GameView>>,
    session: Option<Session>,
    game_id: Option<String>,
    app: Option<tauri::AppHandle>,
    save_mode: Option<crate::saves::MergeMode>,
    save_set_id: Option<String>,
    session_gen: u64,
    playtime: Option<crate::play::PlaytimeSession>,
    playback: Option<Playback>,
    /// True while a `.bat`/`.cmd` script runs behind the run page before
    /// showing a window or entering game mode (which owns audio focus).
    script_hidden: bool,
    /// Shared lifecycle, audio focus and overlay pause gates.
    lifecycle: adv_shell::mobile::Lifecycle,
    audio_ducked: bool,
    touch_mode: adv_shell::mobile::TouchMode,
    /// The surface's placement and the screen's occlusion, with the
    /// view's pixels per point (AND-APP-16).
    screen: Option<(adv_shell::mobile::Layout, f64)>,
}

/// The SurfaceView's window, with a reference of our own.
struct Surface {
    window: NonNull<ANativeWindow>,
    size: (u32, u32),
}
impl Surface {
    fn new(window: NonNull<ANativeWindow>, size: (u32, u32)) -> Self {
        // SAFETY: the caller borrows a live window for this call.
        unsafe { ndk_sys::ANativeWindow_acquire(window.as_ptr()) };
        Self { window, size }
    }
}
impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: balanced with the acquire in `new`.
        unsafe { ndk_sys::ANativeWindow_release(self.window.as_ptr()) };
    }
}

impl Host {
    fn checkpoint_saves(&self) {
        if let (Some(app), Some(session), Some(game_id), Some(mode)) =
            (&self.app, &self.session, &self.game_id, self.save_mode)
        {
            crate::play::checkpoint_saves(
                app.clone(),
                game_id.clone(),
                self.save_set_id.clone(),
                session.save_snapshot(),
                mode,
                self.session_gen,
            );
        }
    }

    fn checkpoint_playtime(&self) {
        if let (Some(app), Some(playtime)) = (&self.app, &self.playtime) {
            playtime.checkpoint(app.clone(), None);
        }
    }

    /// AND-APP-3: the game runs only while resumed, with audio focus and no overlay pause.
    /// Hidden scripts have not entered game mode or requested audio focus yet.
    fn apply_pause(&self) {
        if let Some(session) = &self.session {
            let paused = if self.script_hidden {
                self.lifecycle.paused_without_audio_focus()
            } else {
                self.lifecycle.paused()
            };
            session.set_paused(paused);
            if let Some(playtime) = &self.playtime {
                playtime.set_paused(paused);
            }
        }
    }

    fn attach(&self) {
        if let Some(view) = &self.view {
            let (window, (width, height)) = match &self.surface {
                Some(surface) => (Some(surface.window), surface.size),
                None => (None, (0, 0)),
            };
            // SAFETY: `surface` keeps its reference until the view is detached
            // from it by the next `attach`; the view also acquires its own.
            unsafe { view.set_window(window, width, height) };
        }
    }
}

pub(crate) fn surface(window: Option<NonNull<ANativeWindow>>, width: u32, height: u32) {
    HOST.with_borrow_mut(|host| {
        let previous = host.surface.take();
        host.surface = window.map(|window| Surface::new(window, (width, height)));
        host.attach();
        drop(previous);
    });
}

/// Places the game surface clear of the screen's cutouts and returns its
/// area; `width`, `height` and `occlusion` are in points.
pub(crate) fn screen(
    width: f64,
    height: f64,
    occlusion: adv_shell::mobile::Occlusion,
    scale: f64,
) -> adv_shell::mobile::Rect {
    let game = occlusion.content(width, height);
    let layout = adv_shell::mobile::Layout {
        width,
        height,
        game,
        occlusion,
    };
    HOST.with_borrow_mut(|host| {
        if let Some(view) = &host.view {
            view.set_screen(layout.clone(), scale);
        }
        host.screen = Some((layout, scale));
    });
    game
}

fn touch_action(action: i32) -> Option<TouchAction> {
    Some(match action {
        0 => TouchAction::Down,
        1 => TouchAction::Up,
        2 => TouchAction::Move,
        3 => TouchAction::Cancel,
        _ => return None,
    })
}

fn with_view(f: impl FnOnce(&GameView)) {
    HOST.with_borrow(|host| {
        if host.session.is_some()
            && let Some(view) = &host.view
        {
            f(view);
        }
    });
}

pub(crate) fn touch(pointer: i32, action: i32, x: f32, y: f32, radius: f32) {
    if let Some(action) = touch_action(action) {
        with_view(|view| view.touch(pointer, action, x, y, radius));
    }
}

/// A stylus event from the container ([`crate::android`]'s `nativePen`).
pub(crate) fn pen(action: i32, x: f32, y: f32, eraser: bool, buttons: i32) {
    use adv_shell::mobile::{PenButtons, PenTool};
    let buttons = PenButtons {
        primary: buttons & 1 != 0,
        secondary: buttons & 2 != 0,
    };
    with_view(|view| match action {
        7 => view.pen_hover(x, y, buttons),
        10 => view.pen_hover_exit(),
        11 => view.pen_buttons(buttons),
        _ => {
            if let Some(action) = touch_action(action) {
                let tool = if eraser {
                    PenTool::Eraser
                } else {
                    PenTool::Tip
                };
                view.pen_touch(action, x, y, tool, buttons);
            }
        }
    });
}

/// A mouse or trackpad pointer from the container; `buttons` holds left (1),
/// right (2) and middle (4).
pub(crate) fn mouse(x: f32, y: f32, buttons: i32) {
    let buttons = adv_shell::mobile::MouseButtons {
        left: buttons & 1 != 0,
        right: buttons & 2 != 0,
        middle: buttons & 4 != 0,
    };
    with_view(|view| view.mouse_pointer(x, y, buttons));
}

pub(crate) fn wheel(notches: f32) {
    with_view(|view| view.mouse_wheel(adv_shell::mobile::WheelTurn::Notches(notches)));
}

/// Offers a hardware key to the game; true when it took it (AND-APP-20).
pub(crate) fn key(code: i32, down: bool, repeat: bool, claimed: bool) -> bool {
    let mut taken = false;
    with_view(|view| taken = view.key(code, down, repeat, claimed));
    taken
}

/// The activity's window lost focus.
pub(crate) fn focus_lost() {
    with_view(GameView::focus_lost);
}

pub(crate) fn lifecycle(resumed: bool) {
    HOST.with_borrow_mut(|host| {
        if !resumed {
            host.checkpoint_saves();
        }
        host.lifecycle.set_resumed(resumed);
        if let Some(session) = &host.session {
            session.set_active(resumed);
        }
        host.apply_pause();
        if !resumed {
            host.checkpoint_playtime();
        }
    });
}

pub(crate) fn trim_memory() {
    HOST.with_borrow(|host| {
        if let Some(session) = &host.session {
            session.trim_memory();
        }
    });
}

pub(crate) fn audio_focus(active: bool) {
    HOST.with_borrow_mut(|host| {
        host.lifecycle.set_audio_focus(active);
        host.apply_pause();
        if !active {
            host.checkpoint_playtime();
        }
    });
}

pub(crate) fn audio_duck(ducked: bool) {
    HOST.with_borrow_mut(|host| {
        host.audio_ducked = ducked;
        if let Some(session) = &host.session {
            session.set_audio_ducked(ducked);
        }
    });
}

/// Immediately pauses an actively playing session when audio output becomes
/// noisy (such as unplugging headphones) and returns whether the overlay
/// pause menu should open.
pub(crate) fn audio_becoming_noisy() -> bool {
    HOST.with_borrow_mut(|host| {
        if host.session.is_none() || host.script_hidden || host.lifecycle.paused() {
            return false;
        }
        host.lifecycle.set_overlay_pause(true);
        host.apply_pause();
        host.checkpoint_playtime();
        true
    })
}

/// Runs `f` on the UI thread and waits for its answer.
async fn on_ui<R: Send + 'static>(
    window: &WebviewWindow,
    f: impl FnOnce() -> Result<R, String> + Send + 'static,
) -> Result<R, String> {
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    window
        .with_webview(move |webview| {
            webview.jni_handle().exec(move |_, _, _| {
                let _ = reply.send(f());
            });
        })
        .map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || result.recv().map_err(|e| e.to_string())?)
        .await
        .map_err(|error| error.to_string())?
}

fn with_session<R>(f: impl FnOnce(&mut Host, &Session) -> R) -> Result<R, String> {
    HOST.with_borrow_mut(|host| {
        let session = host.session.take().ok_or("no game is running")?;
        let result = f(host, &session);
        host.session = Some(session);
        Ok(result)
    })
}

#[tauri::command]
pub async fn start_game(
    window: WebviewWindow,
    id: String,
    filter: String,
    playback: Playback,
) -> Result<(), String> {
    let filter = crate::play::upscaler(&filter)?;
    let files = window.state::<crate::game_storage::Activity>().acquire()?;
    let launch = playback.launch(window.app_handle(), &id)?;
    let script = playback.script();
    let exe_for_saves = launch.exe.clone();
    let (options, console, save_mode) = playback.prepare(window.app_handle(), &id, launch).await?;
    let (save_set_id, revert_to_set_id) = if save_mode == crate::saves::MergeMode::MainGame {
        crate::save_sets::prepare_for_launch(window.app_handle(), &id, exe_for_saves).await?
    } else {
        (None, None)
    };
    let host_window = window.clone();
    on_ui(&window, move || {
        HOST.with_borrow_mut(|host| {
            if host.session.is_some() {
                return Err("a game is already running".into());
            }
            let (surface_window, size) = {
                let surface = host
                    .surface
                    .as_ref()
                    .ok_or("the game surface is not ready")?;
                (surface.window, surface.size)
            };
            let view = GameView::new(size.0, size.1)?;
            view.set_listener(crate::mobile_view::listener(
                host_window.clone(),
                android::set_cursor,
            ));
            view.set_touch_mode(host.touch_mode);
            if let Some((screen, scale)) = &host.screen {
                view.set_screen(screen.clone(), *scale);
            }
            host.view = Some(view.clone());
            host.attach();
            let finished_window = host_window.clone();
            let game_id_for_host = id.clone();
            let session_gen = crate::play::next_session_gen();
            let playtime = crate::play::PlaytimeSession::new(id.clone(), session_gen, script);
            let finished_playtime = playtime.clone();
            let save_set_for_host = save_set_id.clone();
            // SAFETY: `host.surface` keeps `surface_window` alive across this call
            // and `Session::new_with_execution_surface` acquires its own reference.
            let session = unsafe {
                Session::new_with_execution_surface(
                    view,
                    surface_window,
                    size,
                    options,
                    Box::new(move |result| {
                        // Dropped after the borrow: teardown must not run inside it.
                        let ended = HOST.with_borrow_mut(|host| {
                            host.playback.take();
                            host.playtime.take();
                            host.game_id = None;
                            host.save_mode = None;
                            host.save_set_id = None;
                            host.script_hidden = false;
                            host.audio_ducked = false;
                            (host.session.take(), host.view.take())
                        });
                        drop(ended);
                        crate::gamepad::on_pause_or_stop();
                        if let Err(error) =
                            android::set_game_mode(finished_window.app_handle(), false)
                        {
                            log::error!("leaving game mode: {error}");
                        }
                        crate::play::finished(
                            &finished_window,
                            id,
                            result,
                            finished_playtime,
                            save_mode,
                            save_set_id,
                            revert_to_set_id,
                            session_gen,
                            None,
                            Some(files),
                        );
                    }),
                    &host_window.state::<adv_shell::Execution>(),
                )
            };
            let session = match session {
                Ok(session) => session,
                Err(error) => {
                    host.view.take();
                    return Err(error);
                }
            };
            session.set_active(host.lifecycle.foreground());
            session.set_audio_ducked(host.audio_ducked);
            session.set_upscaler(filter);
            if let Err(error) = playback.apply(&session) {
                host.view.take();
                return Err(error);
            }
            // A script runs behind the run page until it shows something.
            if script {
                let shown_window = host_window.clone();
                let shown_id = game_id_for_host.clone();
                session.observe_shown(move || {
                    crate::play::shown(&shown_window, &shown_id);
                    // Requesting audio focus calls back into HOST.
                    let app = shown_window.app_handle().clone();
                    let _ = shown_window.run_on_main_thread(move || {
                        if let Err(error) = android::enter_game_mode_if(&app, || {
                            HOST.with_borrow_mut(|host| {
                                if host.session.is_none() {
                                    return false;
                                }
                                host.script_hidden = false;
                                host.apply_pause();
                                true
                            })
                        }) {
                            log::error!("entering game mode: {error}");
                        }
                    });
                });
            }
            crate::play::started(console, &playtime);
            host.session = Some(session);
            host.game_id = Some(game_id_for_host);
            host.app = Some(host_window.app_handle().clone());
            host.save_mode = Some(save_mode);
            host.save_set_id = save_set_for_host;
            host.session_gen = session_gen;
            host.playtime = Some(playtime);
            host.playback = Some(playback);
            host.script_hidden = script;
            host.lifecycle.set_overlay_pause(false);
            host.apply_pause();
            Ok(())
        })?;
        // Requesting audio focus calls back into HOST, so it follows the borrow.
        if script {
            return Ok(());
        }
        android::set_game_mode(host_window.app_handle(), true).map_err(|e| e.to_string())
    })
    .await
}

/// Asks the running game to close, or forces it.
#[tauri::command]
pub async fn stop_game(window: WebviewWindow, force: bool) -> Result<(), String> {
    if force {
        crate::network::abandon();
    }
    on_ui(&window, move || {
        with_session(|_, session| {
            if force {
                session.force_close();
            } else {
                session.request_close();
            }
        })
    })
    .await
}

/// Answers a guest menu the overlay listed from `game_menu`.
#[tauri::command]
pub async fn game_menu(
    window: WebviewWindow,
    input: crate::mobile_view::MenuInput,
) -> Result<(), String> {
    on_ui(&window, move || {
        with_session(|_, session| {
            for event in crate::mobile_view::menu_events(input) {
                session.menu_event(event);
            }
        })
    })
    .await
}

/// Answers a guest dialog the overlay drew from `game_dialogs`.
#[tauri::command]
pub async fn game_dialog(
    window: WebviewWindow,
    input: crate::mobile_view::DialogInput,
) -> Result<(), String> {
    on_ui(&window, move || {
        with_session(|_, session| {
            for event in crate::mobile_view::dialog_events(input) {
                session.dialog_event(event);
            }
        })
    })
    .await
}

#[tauri::command]
pub async fn post_text(window: WebviewWindow, text: String) -> Result<usize, String> {
    on_ui(&window, move || {
        with_session(|_, session| session.post_text(&text))
    })
    .await
}

/// Pause or resume the running game while the overlay's pause menu or report is open.
#[tauri::command]
pub async fn pause_game(window: WebviewWindow, paused: bool) -> Result<(), String> {
    on_ui(&window, move || {
        with_session(|host, session| {
            if paused
                && let (Some(app), Some(game_id), Some(mode)) =
                    (&host.app, &host.game_id, host.save_mode)
            {
                crate::play::checkpoint_saves(
                    app.clone(),
                    game_id.clone(),
                    host.save_set_id.clone(),
                    session.save_snapshot(),
                    mode,
                    host.session_gen,
                );
            }
            host.lifecycle.set_overlay_pause(paused);
        })?;
        HOST.with_borrow(|host| {
            host.apply_pause();
            if paused {
                host.checkpoint_playtime();
            }
        });
        if paused {
            crate::gamepad::on_pause_or_stop();
        }
        Ok(())
    })
    .await
}

/// Captures a live report snapshot from the currently running session, if any.
#[tauri::command]
pub async fn live_report_summary(
    window: WebviewWindow,
) -> Result<Option<adv_report::RunSummary>, String> {
    let pending = on_ui(&window, move || {
        Ok(HOST.with_borrow(|host| {
            host.session
                .as_ref()
                .map(|session| session.report_snapshot())
        }))
    })
    .await?;
    match pending {
        Some((rx, settings)) => Ok(Some(crate::play::live_summary_wait(rx, settings).await?)),
        None => Ok(None),
    }
}

/// Puts another of the game's disc images in drive `letter` while it runs.
#[tauri::command]
pub async fn change_disc(
    window: WebviewWindow,
    letter: char,
    path: std::path::PathBuf,
) -> Result<(), String> {
    let changed = on_ui(&window, move || {
        with_session(|_, session| session.change_disc(letter, path))
    })
    .await?;
    crate::play::disc_changed(changed).await
}

/// Saves the game's frame, as it drew it, in its screenshot folder.
#[tauri::command]
pub async fn game_screenshot(
    window: WebviewWindow,
    game_id: String,
    title: String,
) -> Result<(), String> {
    let path = crate::screenshot::new_path(window.app_handle(), &game_id, &title)?;
    capture(&window, path).await
}

/// Writes the game's frame to `path` as a PNG.
pub(crate) async fn capture(
    window: &WebviewWindow,
    path: std::path::PathBuf,
) -> Result<(), String> {
    let pending = on_ui(window, move || {
        with_session(|_, session| session.screenshot(path))
    })
    .await?;
    crate::screenshot::wait(pending).await
}

#[tauri::command]
pub async fn game_set_subtitles(
    window: WebviewWindow,
    subscription: Option<u32>,
) -> Result<(), String> {
    let sink = subscription.map(|id| crate::play::subtitle_sink(window.clone(), id));
    on_ui(&window, move || {
        with_session(|_, session| session.set_subtitles(sink))
    })
    .await
}

#[tauri::command]
pub async fn game_set_subtitle_delay(window: WebviewWindow, delay_ms: u16) -> Result<(), String> {
    on_ui(&window, move || {
        with_session(|_, session| session.set_subtitle_delay(delay_ms))
    })
    .await
}

#[tauri::command]
pub async fn game_set_text_hook(window: WebviewWindow, code: String) -> Result<(), String> {
    let pending = on_ui(&window, move || {
        with_session(|_, session| session.set_text_hook(code))
    })
    .await?;
    crate::play::hook_changed(pending).await
}

#[tauri::command]
pub async fn set_game_filter(window: WebviewWindow, filter: String) -> Result<(), String> {
    let filter = crate::play::upscaler(&filter)?;
    on_ui(&window, move || {
        with_session(|_, session| session.set_upscaler(filter))
    })
    .await
}

#[tauri::command]
pub async fn set_game_playback(window: WebviewWindow, playback: Playback) -> Result<(), String> {
    on_ui(&window, move || {
        with_session(|host, session| {
            playback.apply(session)?;
            host.playback = Some(playback);
            Ok(())
        })?
    })
    .await
}

#[tauri::command]
pub async fn game_fps(window: WebviewWindow) -> Result<f64, String> {
    on_ui(&window, || {
        Ok(with_session(|_, session| session.fps()).unwrap_or(0.0))
    })
    .await
}

/// Whether the game has shown its first frame; the overlay waits for it.
#[tauri::command]
pub async fn game_presented(window: WebviewWindow) -> Result<bool, String> {
    on_ui(&window, || {
        Ok(with_session(|_, session| session.presented()).unwrap_or(false))
    })
    .await
}

/// The performance overlay's frame graph: milliseconds between the presents
/// of the last second.
#[tauri::command]
pub async fn game_frames(window: WebviewWindow) -> Result<Vec<f32>, String> {
    on_ui(&window, || {
        Ok(with_session(|_, session| session.frame_intervals()).unwrap_or_default())
    })
    .await
}

/// Direct touch or the trackpad cursor, kept for later games (AND-APP-14).
#[tauri::command]
pub async fn set_touch_mode(window: WebviewWindow, mode: String) -> Result<(), String> {
    let mode = crate::mobile_view::touch_mode(&mode)?;
    on_ui(&window, move || {
        HOST.with_borrow_mut(|host| {
            host.touch_mode = mode;
            if let Some(view) = &host.view {
                view.set_touch_mode(mode);
            }
        });
        Ok(())
    })
    .await
}

/// The overlay's mouse buttons, pressed at the touch or trackpad cursor.
#[tauri::command]
pub async fn game_mouse_button(
    window: WebviewWindow,
    right: Option<bool>,
    button: Option<u8>,
    down: bool,
) -> Result<(), String> {
    let code = button.unwrap_or(if right.unwrap_or(false) { 1 } else { 0 });
    on_ui(&window, move || {
        HOST.with_borrow(|host| {
            let view = host.view.as_ref().ok_or("no game is running")?;
            view.mouse_button_code(code, down);
            Ok(())
        })
    })
    .await
}

/// The overlay's keys: Backspace, Enter, Esc, Space, Tab and Ctrl, as virtual keys.
#[tauri::command]
pub async fn game_key(window: WebviewWindow, key: u32, down: bool) -> Result<(), String> {
    on_ui(&window, move || {
        HOST.with_borrow(|host| {
            let view = host.view.as_ref().ok_or("no game is running")?;
            view.overlay_key(key, down);
            Ok(())
        })
    })
    .await
}

/// Locks Ctrl down for the overlay, or lets it go ([`crate::ctrl_lock`]).
#[tauri::command]
pub async fn game_lock_ctrl(window: WebviewWindow, locked: bool) -> Result<(), String> {
    let app = window.app_handle().clone();
    on_ui(&window, move || {
        let allow = !locked || HOST.with_borrow(|host| !host.lifecycle.paused());
        if allow {
            crate::ctrl_lock::set(locked);
            lock_ctrl(locked);
        } else {
            crate::ctrl_lock::set(false);
            crate::ctrl_lock::unlocked(&app);
        }
        Ok(())
    })
    .await
}

/// Lets go of or locks the overlay's Ctrl on the UI thread.
pub(crate) fn lock_ctrl(locked: bool) {
    HOST.with_borrow(|host| {
        if let Some(view) = &host.view {
            view.set_ctrl_lock(locked);
        }
    });
}

/// The overlay closed the quick radial a pen opened, so the pen's side
/// button clicks again.
#[tauri::command]
pub async fn game_radial_closed(window: WebviewWindow) -> Result<(), String> {
    on_ui(&window, move || {
        with_view(GameView::radial_closed);
        Ok(())
    })
    .await
}

/// Plays the pen's own haptic for the quick radial: Apple Pencil Pro's on
/// iOS, the device's own on Android.
#[tauri::command]
pub async fn pen_feedback(window: WebviewWindow, completed: bool) -> Result<(), String> {
    let _ = completed;
    crate::haptics::tick(window.app_handle());
    Ok(())
}

/// The overlay's wheel keys, in whole notches.
#[tauri::command]
pub async fn game_wheel(window: WebviewWindow, notches: i32) -> Result<(), String> {
    on_ui(&window, move || {
        HOST.with_borrow(|host| {
            let view = host.view.as_ref().ok_or("no game is running")?;
            view.wheel(notches);
            Ok(())
        })
    })
    .await
}

pub(crate) fn gamepad_game_state() -> (Option<String>, bool) {
    HOST.with_borrow(|host| {
        if host.session.is_some() {
            (host.game_id.clone(), host.lifecycle.paused())
        } else {
            (None, false)
        }
    })
}

pub(crate) fn wake_overlay() {}

/// Runs `f` on the Activity UI thread that owns [`HOST`].
pub(crate) fn run_on_host_thread(app: &tauri::AppHandle, f: impl FnOnce() + Send + 'static) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.with_webview(move |webview| {
            webview.jni_handle().exec(move |_, _, _| f());
        });
    }
}

pub(crate) fn dispatch_gamepad_output(output: adv_shell::gamepad::GamepadOutput) {
    use adv_shell::gamepad::GamepadOutput;
    HOST.with_borrow(|host| {
        let Some(session) = host.session.as_ref() else {
            return;
        };
        match output {
            GamepadOutput::Key { vk, down } => session.synthetic_key(vk, down),
            GamepadOutput::MouseButton { button, down } => {
                session.synthetic_mouse_button(button, down);
            }
            GamepadOutput::Wheel { notches } => session.synthetic_wheel(notches),
            GamepadOutput::MouseMove { dx, dy } => session.synthetic_cursor_delta(dx, dy),
            GamepadOutput::System(_) | GamepadOutput::Latched { .. } | GamepadOutput::Radial(_) => {
            }
        }
    });
}
