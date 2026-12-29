//! macOS game ownership on Tauri's main AppKit thread.
use crate::overlay::OverlayState;
pub use crate::play::Playback;
use crate::play::upscaler;
use adv_shell::overlay::Target;
use adv_shell::{
    Session,
    window::{GameContainer, GameView},
};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, NSObject, ProtocolObject},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationDidBecomeActiveNotification,
    NSApplicationDidResignActiveNotification, NSEvent, NSView, NSWindow,
    NSWindowDidChangeOcclusionStateNotification, NSWindowDidDeminiaturizeNotification,
    NSWindowDidMiniaturizeNotification, NSWindowDidUpdateNotification, NSWindowOcclusionState,
    NSWorkspace, NSWorkspaceDidWakeNotification, NSWorkspaceWillPowerOffNotification,
    NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{
    NSAppleEventManager, NSNotificationCenter, NSObjectProtocol, NSOperationQueue,
};
use std::{
    cell::RefCell,
    time::{Duration, Instant},
};
use tauri::{Emitter, Manager, WebviewWindow};

/// `kCoreEventClass` and `kAEQuitApplication`.
const CORE_EVENT_CLASS: u32 = u32::from_be_bytes(*b"aevt");
const QUIT_APPLICATION: u32 = u32::from_be_bytes(*b"quit");

define_class!(
    // tao's application delegate has no applicationShouldTerminate:, so the
    // default quit event (Dock Quit, logout, restart, shut down) would end the
    // process without asking the game. This handler routes it through
    // AppHandle::exit, which run_event can defer until the game has closed.
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = tauri::AppHandle]
    struct QuitHandler;
    unsafe impl NSObjectProtocol for QuitHandler {}
    impl QuitHandler {
        #[unsafe(method(handleQuit:withReplyEvent:))]
        fn handle_quit(&self, _event: &AnyObject, _reply: &AnyObject) {
            self.ivars().exit(0);
        }
    }
);

thread_local! {
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
}
struct Host {
    container: Retained<GameContainer>,
    app: tauri::AppHandle,
    session: Option<Session>,
    game_id: Option<String>,
    save_mode: crate::saves::MergeMode,
    save_set_id: Option<String>,
    session_gen: u64,
    playtime: Option<crate::play::PlaytimeSession>,
    playback: Option<Playback>,
    paused: bool,
    sleeping: bool,
    /// The exit code the application quits with once the game has closed.
    exit: Option<i32>,
    /// When the close button or Quit last asked the game to close.
    asked: Option<Instant>,
    quit: Retained<QuitHandler>,
    /// The last overlay change applied to the webview's visibility.
    overlay_change: u64,
    observers: Vec<Observer>,
}
/// A block observer and the notification center it is registered with.
type Observer = (
    Retained<NSNotificationCenter>,
    Retained<ProtocolObject<dyn NSObjectProtocol>>,
);
impl Host {
    fn focus(&self, target: Target) {
        let views = self.container.subviews();
        let view = if target == Target::Game && self.session.is_some() {
            views.firstObject().unwrap()
        } else {
            views.lastObject().unwrap()
        };
        self.container
            .window()
            .unwrap()
            .makeFirstResponder(Some(&view));
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        for (center, observer) in &self.observers {
            unsafe { center.removeObserver((**observer).as_ref()) };
        }
    }
}

pub fn setup(app: &tauri::App) -> tauri::Result<()> {
    let window = app.get_webview_window("main").unwrap();
    let handle = app.handle().clone();
    window.with_webview(move |native| {
        // with_webview supplies the retained WKWebView on the main thread.
        let webview = unsafe { &*native.inner().cast::<NSView>() };
        let container =
            GameContainer::new(webview, handle.state::<OverlayState>().router.clone()).unwrap();
        let mtm = MainThreadMarker::new().unwrap();
        let native_window = container.window().unwrap();
        native_window.setAcceptsMouseMovedEvents(true);
        let center = NSNotificationCenter::defaultCenter();
        let mut observers = vec![(
            center.clone(),
            crate::subtitle_menu::mac::observe(&center, handle.clone(), mtm),
        )];
        for name in unsafe {
            [
                NSWindowDidMiniaturizeNotification,
                NSWindowDidDeminiaturizeNotification,
                NSWindowDidChangeOcclusionStateNotification,
                NSWindowDidUpdateNotification,
            ]
        } {
            let block = block2::RcBlock::new(
                move |note: std::ptr::NonNull<objc2_foundation::NSNotification>| {
                    MainThreadMarker::new().unwrap();
                    let object = unsafe { note.as_ref().object() }.unwrap();
                    let window = object.downcast_ref::<NSWindow>().unwrap();
                    if name == unsafe { NSWindowDidUpdateNotification } {
                        crate::chrome::update_full_screen_bars(window);
                        return;
                    }
                    HOST.with_borrow(|host| {
                        if let Some(session) = host.as_ref().and_then(|host| host.session.as_ref())
                        {
                            if name == unsafe { NSWindowDidChangeOcclusionStateNotification } {
                                session.set_occluded(
                                    !window
                                        .occlusionState()
                                        .contains(NSWindowOcclusionState::Visible),
                                );
                            } else {
                                session.set_minimized(window.isMiniaturized());
                            }
                        }
                    });
                },
            );
            observers.push((center.clone(), unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    Some(&native_window),
                    Some(&NSOperationQueue::mainQueue()),
                    &block,
                )
            }));
        }
        for name in unsafe {
            [
                NSApplicationDidBecomeActiveNotification,
                NSApplicationDidResignActiveNotification,
            ]
        } {
            // Activation follows the application, as in the CLI shell: a guest
            // dialog taking key status from the game window keeps it active.
            let block = block2::RcBlock::new(
                move |_: std::ptr::NonNull<objc2_foundation::NSNotification>| {
                    HOST.with_borrow(|host| {
                        if let Some(host) = host.as_ref()
                            && let Some(session) = host.session.as_ref()
                        {
                            let active =
                                name == unsafe { NSApplicationDidBecomeActiveNotification };
                            session.set_active(active);
                            host.apply_pause();
                            if !active {
                                host.checkpoint_playtime();
                            }
                        }
                    });
                },
            );
            observers.push((center.clone(), unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    None,
                    Some(&NSOperationQueue::mainQueue()),
                    &block,
                )
            }));
        }
        let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
        for name in unsafe {
            [
                NSWorkspaceWillSleepNotification,
                NSWorkspaceDidWakeNotification,
                NSWorkspaceWillPowerOffNotification,
            ]
        } {
            let wake_app = handle.clone();
            let block = block2::RcBlock::new(
                move |_: std::ptr::NonNull<objc2_foundation::NSNotification>| {
                    if name == unsafe { NSWorkspaceDidWakeNotification } {
                        crate::sync_lan::on_wake(&wake_app);
                    }
                    HOST.with_borrow_mut(|host| {
                        if let Some(host) = host.as_mut()
                            && host.session.is_some()
                        {
                            if name == unsafe { NSWorkspaceWillPowerOffNotification } {
                                host.checkpoint_saves();
                                host.checkpoint_playtime();
                                // Workspace does not distinguish logout, restart and power-off.
                                if let Some(session) = host.session.as_ref() {
                                    session.power_off();
                                }
                            } else {
                                let sleeping = name == unsafe { NSWorkspaceWillSleepNotification };
                                if sleeping {
                                    host.checkpoint_saves();
                                }
                                host.sleeping = sleeping;
                                host.apply_pause();
                                if sleeping {
                                    host.checkpoint_playtime();
                                }
                                if let Some(session) = host.session.as_ref() {
                                    session.sleep(sleeping);
                                }
                            }
                        }
                    });
                },
            );
            observers.push((workspace.clone(), unsafe {
                workspace.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    None,
                    Some(&NSOperationQueue::mainQueue()),
                    &block,
                )
            }));
        }
        let quit = QuitHandler::alloc(mtm).set_ivars(handle.clone());
        let quit: Retained<QuitHandler> = unsafe { msg_send![super(quit), init] };
        HOST.with_borrow_mut(|host| {
            *host = Some(Host {
                container,
                app: handle.clone(),
                session: None,
                game_id: None,
                save_mode: crate::saves::MergeMode::Disabled,
                save_set_id: None,
                session_gen: 0,
                playtime: None,
                playback: None,
                paused: false,
                sleeping: false,
                exit: None,
                asked: None,
                quit,
                observers,
                overlay_change: 0,
            })
        });
        crate::gamepad_apple::setup();
    })?;
    let handle = app.handle().clone();
    app.state::<OverlayState>().on_change(move |input, change| {
        let target = input.keyboard();
        let visible = input.visible;
        let _ = handle.run_on_main_thread(move || {
            HOST.with_borrow_mut(|host| {
                if let Some(host) = host {
                    host.focus(target);
                    // Changes from before the latest wake are stale.
                    if change > host.overlay_change {
                        host.overlay_change = change;
                        host.container.set_overlay_visible(visible);
                    }
                }
            })
        });
    });
    Ok(())
}

/// Emits a menu command after showing the overlay: a hidden WKWebView runs no
/// animation frames, so it could never publish what the command shows.
pub(crate) fn command<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    event: &'static str,
    payload: impl serde::Serialize + Clone + Send + 'static,
) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        wake_overlay();
        let _ = handle.emit(event, payload);
    });
}

pub(crate) fn pause<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    command(app, "pause", ());
}

#[tauri::command]
pub async fn start_game(
    window: WebviewWindow,
    id: String,
    filter: String,
    playback: Playback,
) -> Result<(), String> {
    let filter = upscaler(&filter)?;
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
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    let host_window = window.clone();
    window
        .run_on_main_thread(move || {
            let started = HOST.with_borrow_mut(|host| {
                let host = host.as_mut().unwrap();
                if host.session.is_some() {
                    return Err("a game is already running".into());
                }
                let view = GameView::new(640, 480)?;
                // A script runs behind the run page until it shows something.
                host.container.set_game(Some(&view), !script);
                let damage_id = id.clone();
                let finished_window = host_window.clone();
                let session_gen = crate::play::next_session_gen();
                let playtime = crate::play::PlaytimeSession::new(id.clone(), session_gen, script);
                let finished_playtime = playtime.clone();
                let save_set_for_host = save_set_id.clone();
                let session = Session::new_with_execution(
                    view,
                    options,
                    Box::new(move |result| {
                        let exit = HOST.with_borrow_mut(|host| {
                            let host = host.as_mut().unwrap();
                            host.session.take();
                            host.playtime.take();
                            host.sleeping = false;
                            host.game_id = None;
                            host.save_mode = crate::saves::MergeMode::Disabled;
                            host.save_set_id = None;
                            host.container.set_game(None, false);
                            host.focus(Target::Overlay);
                            host.asked = None;
                            host.exit.take()
                        });
                        crate::gamepad::on_pause_or_stop();
                        if crate::ctrl_lock::take() {
                            crate::ctrl_lock::unlocked(finished_window.app_handle());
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
                            exit,
                            Some(files),
                        );
                    }),
                    &host_window.state::<adv_shell::Execution>(),
                );
                match session {
                    Ok(session) => {
                        let native = host.container.window().unwrap();
                        session.set_active(
                            NSApplication::sharedApplication(MainThreadMarker::new().unwrap())
                                .isActive(),
                        );
                        session.set_minimized(native.isMiniaturized());
                        session.set_occluded(
                            !native
                                .occlusionState()
                                .contains(NSWindowOcclusionState::Visible),
                        );
                        session.set_upscaler(filter);
                        playback.apply(&session)?;
                        let damage_window = host_window.clone();
                        let damage_id_for_host = damage_id.clone();
                        session.observe_damage(move |ratios| {
                            let _ = damage_window.emit("game_damage_ratios", (&damage_id, ratios));
                        });
                        if script {
                            let shown_window = host_window.clone();
                            let shown_id = damage_id_for_host.clone();
                            session.observe_shown(move || {
                                crate::play::shown(&shown_window, &shown_id);
                                // Not inside the frontend tick that called this.
                                let _ = shown_window.run_on_main_thread(|| {
                                    HOST.with_borrow(|host| {
                                        if let Some(host) = host {
                                            host.container.show_game();
                                        }
                                    });
                                });
                            });
                        }
                        crate::play::started(console, &playtime);
                        host.session = Some(session);
                        host.game_id = Some(damage_id_for_host);
                        host.save_mode = save_mode;
                        host.save_set_id = save_set_for_host;
                        host.session_gen = session_gen;
                        host.playtime = Some(playtime);
                        host.playback = Some(playback);
                        host.paused = false;
                        host.sleeping = false;
                        host.apply_pause();
                        // AppKit installs its own quit handler while the app
                        // finishes launching; replace it once a game starts.
                        unsafe {
                            let _: () = msg_send![
                                &*NSAppleEventManager::sharedAppleEventManager(),
                                setEventHandler: &*host.quit,
                                andSelector: sel!(handleQuit:withReplyEvent:),
                                forEventClass: CORE_EVENT_CLASS,
                                andEventID: QUIT_APPLICATION
                            ];
                        }
                        host.focus(host_window.state::<OverlayState>().router().keyboard());
                        Ok(())
                    }
                    Err(error) => {
                        host.container.set_game(None, false);
                        host.focus(Target::Overlay);
                        Err(error)
                    }
                }
            });
            let _ = reply.send(started);
        })
        .map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        result.recv().map_err(|error| error.to_string())?
    })
    .await
    .map_err(|error| error.to_string())?
}

/// The close button or Quit, pressed while a game runs: asks the game to close
/// while the launcher stays, or forces it when pressed again soon after
/// (HOST-LIFE-8). Returns false when no game is running.
pub(crate) fn end_game() -> bool {
    HOST.with_borrow_mut(|host| host.as_mut().is_some_and(Host::end_game))
}

/// Asks the running game to close, or forces it.
#[tauri::command]
pub async fn stop_game(window: WebviewWindow, force: bool) -> Result<(), String> {
    if force {
        crate::network::abandon();
    }
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    window
        .run_on_main_thread(move || {
            let stopped = HOST
                .with_borrow(|host| {
                    let session = host.as_ref()?.session.as_ref()?;
                    if force {
                        session.force_close();
                    } else {
                        session.request_close();
                    }
                    Some(())
                })
                .ok_or("no game is running".to_string());
            let _ = reply.send(stopped);
        })
        .map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || result.recv().map_err(|e| e.to_string())?)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn post_text(window: WebviewWindow, text: String) -> Result<usize, String> {
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    window
        .run_on_main_thread(move || {
            let posted = HOST.with_borrow(|host| {
                host.as_ref()
                    .and_then(|host| host.session.as_ref())
                    .map(|session| session.post_text(&text))
                    .ok_or_else(|| "no game is running".to_string())
            });
            let _ = reply.send(posted);
        })
        .map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        result.recv().map_err(|error| error.to_string())?
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Pause or resume the running game while the overlay's pause menu or report
/// page is open.
#[tauri::command]
pub async fn pause_game(window: WebviewWindow, paused: bool) -> Result<(), String> {
    let app = window.app_handle().clone();
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    window
        .run_on_main_thread(move || {
            let done = HOST.with_borrow_mut(|host| {
                let host = host.as_mut().unwrap();
                if host.session.is_none() {
                    return Err("no game is running".to_string());
                }
                if paused {
                    host.checkpoint_saves();
                }
                host.paused = paused;
                host.apply_pause();
                if paused {
                    host.checkpoint_playtime();
                }
                Ok(())
            });
            if paused {
                crate::gamepad::on_pause_or_stop();
                if crate::ctrl_lock::take() {
                    lock_ctrl(false);
                    crate::ctrl_lock::unlocked(&app);
                }
            }
            let _ = reply.send(done);
        })
        .map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        result.recv().map_err(|error| error.to_string())?
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub fn game_set_subtitles(window: WebviewWindow, subscription: Option<u32>) -> Result<(), String> {
    HOST.with_borrow(|host| {
        let session = host
            .as_ref()
            .and_then(|h| h.session.as_ref())
            .ok_or("no game is running")?;
        session.set_subtitles(subscription.map(|id| crate::play::subtitle_sink(window, id)));
        Ok(())
    })
}

#[tauri::command]
pub fn game_set_subtitle_delay(delay_ms: u16) {
    with_session(|session| session.set_subtitle_delay(delay_ms));
}

#[tauri::command]
pub async fn game_set_text_hook(window: WebviewWindow, code: String) -> Result<(), String> {
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    window
        .run_on_main_thread(move || {
            with_session(|session| {
                let _ = reply.send(session.set_text_hook(code));
            });
        })
        .map_err(|e| e.to_string())?;
    let pending = tauri::async_runtime::spawn_blocking(move || result.recv())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|_| "no game is running")?;
    crate::play::hook_changed(pending).await
}

#[tauri::command]
pub async fn set_game_filter(window: WebviewWindow, filter: String) -> Result<(), String> {
    let filter = upscaler(&filter)?;
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    window
        .run_on_main_thread(move || {
            let done = HOST.with_borrow(|host| {
                host.as_ref()
                    .and_then(|host| host.session.as_ref())
                    .map(|session| session.set_upscaler(filter))
                    .ok_or_else(|| "no game is running".to_string())
            });
            let _ = reply.send(done);
        })
        .map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        result.recv().map_err(|error| error.to_string())?
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Captures a live report snapshot from the currently running session, if any.
#[tauri::command]
pub async fn live_report_summary(
    window: WebviewWindow,
) -> Result<Option<adv_report::RunSummary>, String> {
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    window
        .run_on_main_thread(move || {
            let pending = HOST.with_borrow(|host| {
                host.as_ref()
                    .and_then(|host| host.session.as_ref())
                    .map(|session| session.report_snapshot())
            });
            let _ = reply.send(pending);
        })
        .map_err(|error| error.to_string())?;
    let pending = tauri::async_runtime::spawn_blocking(move || {
        result.recv().map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())??;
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
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    window
        .run_on_main_thread(move || {
            let done = HOST.with_borrow(|host| {
                host.as_ref()
                    .and_then(|host| host.session.as_ref())
                    .map(|session| session.change_disc(letter, path))
                    .ok_or_else(|| "no game is running".to_string())
            });
            let _ = reply.send(done);
        })
        .map_err(|error| error.to_string())?;
    let changed = tauri::async_runtime::spawn_blocking(move || {
        result.recv().map_err(|error| error.to_string())?
    })
    .await
    .map_err(|error| error.to_string())??;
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
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    window
        .run_on_main_thread(move || {
            let pending = HOST.with_borrow(|host| {
                host.as_ref()
                    .and_then(|host| host.session.as_ref())
                    .map(|session| session.screenshot(path))
            });
            let _ = reply.send(pending);
        })
        .map_err(|error| error.to_string())?;
    let pending = tauri::async_runtime::spawn_blocking(move || result.recv())
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?
        .ok_or("no game is running")?;
    crate::screenshot::wait(pending).await
}

pub fn window_event(window: &tauri::Window, event: &tauri::WindowEvent) {
    if window.label() != "main" {
        return;
    }
    HOST.with_borrow_mut(|host| {
        if let Some(host) = host
            && let Some(session) = &host.session
        {
            match event {
                tauri::WindowEvent::Focused(true) => {
                    host.focus(window.state::<OverlayState>().router().keyboard());
                }
                tauri::WindowEvent::Focused(false) => {
                    session.resign_key();
                    if crate::ctrl_lock::take() {
                        crate::ctrl_lock::unlocked(&host.app);
                    }
                }
                // Closing the window while a game runs ends only the game, as
                // Quit does; the library stays open.
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    host.end_game();
                }
                _ => {}
            }
        }
    });
}

pub fn run_event(_: &tauri::AppHandle, event: tauri::RunEvent) {
    if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
        HOST.with_borrow_mut(|host| {
            if let Some(host) = host
                && let Some(session) = &host.session
            {
                api.prevent_exit();
                // A second quit while the game is still closing forces it,
                // as the standalone shell's Quit item does.
                if host.exit.replace(code.unwrap_or(0)).is_some() {
                    session.force_close();
                } else {
                    session.request_close();
                }
            }
        });
    }
}

impl Host {
    fn checkpoint_saves(&self) {
        if let (Some(session), Some(game_id)) = (&self.session, &self.game_id) {
            crate::play::checkpoint_saves(
                self.app.clone(),
                game_id.clone(),
                self.save_set_id.clone(),
                session.save_snapshot(),
                self.save_mode,
                self.session_gen,
            );
        }
    }

    fn checkpoint_playtime(&self) {
        if let Some(playtime) = &self.playtime {
            playtime.checkpoint(self.app.clone(), None);
        }
    }

    fn end_game(&mut self) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        let now = Instant::now();
        let double_click = Duration::from_secs_f64(NSEvent::doubleClickInterval());
        match crate::close::press(self.asked, now, double_click) {
            crate::close::Press::Ask => {
                self.asked = Some(now);
                session.request_close();
            }
            crate::close::Press::Repeat => {}
            crate::close::Press::Force => session.force_close(),
        }
        true
    }

    fn apply_pause(&self) {
        if let Some(session) = &self.session {
            let background =
                !NSApplication::sharedApplication(MainThreadMarker::new().unwrap()).isActive();
            let guest_paused = self.paused
                || (background
                    && self
                        .playback
                        .as_ref()
                        .is_some_and(|p| p.pause_in_background));
            session.set_paused(guest_paused);
            if let Some(playtime) = &self.playtime {
                playtime.set_paused(guest_paused || self.sleeping);
            }
        }
    }
}
#[tauri::command]
pub fn set_game_playback(playback: Playback) -> Result<(), String> {
    HOST.with_borrow_mut(|host| {
        let host = host.as_mut().unwrap();
        let session = host.session.as_ref().ok_or("no game is running")?;
        playback.apply(session)?;
        host.playback = Some(playback);
        host.apply_pause();
        Ok(())
    })
}
/// Runs `f` on the running game's session, if there is one.
fn with_session(f: impl FnOnce(&Session)) {
    HOST.with_borrow(|host| {
        if let Some(session) = host.as_ref().and_then(|h| h.session.as_ref()) {
            f(session);
        }
    });
}

/// Presses or releases a key for the overlay, such as a quick radial slot;
/// the game takes it as it takes a controller's.
#[tauri::command]
pub fn game_key(key: u32, down: bool) {
    with_session(|session| session.synthetic_key(key, down));
}

/// Presses or releases left (`0`), right (`1`) or middle (`2`) for the overlay.
#[tauri::command]
pub fn game_mouse_button(right: Option<bool>, button: Option<u8>, down: bool) {
    let code = button.unwrap_or(if right.unwrap_or(false) { 1 } else { 0 });
    with_session(|session| session.synthetic_mouse_button(code, down));
}

/// Locks Ctrl down for the overlay, or lets it go ([`crate::ctrl_lock`]).
#[tauri::command]
pub fn game_lock_ctrl(locked: bool) {
    crate::ctrl_lock::set(locked);
    lock_ctrl(locked);
}

pub(crate) fn lock_ctrl(locked: bool) {
    with_session(|session| session.lock_ctrl(locked));
}

/// Turns the wheel for the overlay, in whole notches.
#[tauri::command]
pub fn game_wheel(notches: i32) {
    with_session(|session| session.synthetic_wheel(notches));
}

#[tauri::command]
pub fn game_fps() -> f64 {
    HOST.with_borrow(|host| {
        host.as_ref()
            .and_then(|host| host.session.as_ref())
            .map_or(0.0, Session::fps)
    })
}

pub(crate) fn gamepad_game_state() -> (Option<String>, bool) {
    HOST.with_borrow(|host| match host.as_ref() {
        Some(h) if h.session.is_some() => (h.game_id.clone(), h.paused),
        _ => (None, false),
    })
}

pub(crate) fn wake_overlay() {
    HOST.with_borrow_mut(|host| {
        if let Some(host) = host {
            host.overlay_change = host.app.state::<OverlayState>().changes();
            host.container.set_overlay_visible(true);
        }
    });
}

/// Runs `f` on the thread that owns [`HOST`] (AppKit's main thread on macOS).
pub(crate) fn run_on_host_thread(app: &tauri::AppHandle, f: impl FnOnce() + Send + 'static) {
    let _ = app.run_on_main_thread(f);
}

pub(crate) fn dispatch_gamepad_output(output: adv_shell::gamepad::GamepadOutput) {
    use adv_shell::gamepad::GamepadOutput;
    HOST.with_borrow(|host| {
        let Some(session) = host.as_ref().and_then(|h| h.session.as_ref()) else {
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
