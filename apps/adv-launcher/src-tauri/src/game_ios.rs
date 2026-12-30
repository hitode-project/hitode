//! iOS game ownership on the main thread.
//!
//! Tauri commands run elsewhere, so they reach the main thread through
//! `run_on_main_thread`. The game view sits below the webview in adv-shell's
//! `GameContainer`, which routes each touch with the overlay's claim.
use crate::overlay::OverlayState;
pub use crate::play::Playback;
use adv_shell::{
    Session,
    radial::RadialInput,
    window::{GameContainer, GameView, ViewEvent},
};
use block2::RcBlock;
use objc2::{
    MainThreadMarker, class, msg_send,
    rc::{Allocated, Retained},
    runtime::{AnyClass, AnyObject, Bool, ProtocolObject},
    sel,
};
use objc2_avf_audio::{
    AVAudioSession, AVAudioSessionCategoryPlayback, AVAudioSessionInterruptionNotification,
    AVAudioSessionInterruptionType, AVAudioSessionInterruptionTypeKey,
};
use objc2_foundation::{
    NSNotification, NSNotificationCenter, NSObjectProtocol, NSOperationQueue, NSString, ns_string,
};
use objc2_ui_kit::{
    UIApplication, UIApplicationDidBecomeActiveNotification,
    UIApplicationDidEnterBackgroundNotification, UIApplicationDidReceiveMemoryWarningNotification,
    UIApplicationState, UIApplicationWillResignActiveNotification, UIBackgroundTaskInvalid, UIView,
};
use std::{cell::RefCell, ptr::NonNull, rc::Rc, time::Instant};
use tauri::{AppHandle, Emitter, Manager, WebviewWindow};
use tauri_plugin_storage::StorageExt;

thread_local! {
    static HOST: RefCell<Host> = RefCell::new(Host::default());
}

#[derive(Default)]
struct Host {
    container: Option<Retained<GameContainer>>,
    view: Option<Rc<GameView>>,
    session: Option<Session>,
    game_id: Option<String>,
    app: Option<AppHandle>,
    save_mode: Option<crate::saves::MergeMode>,
    save_set_id: Option<String>,
    session_gen: u64,
    playtime: Option<crate::play::PlaytimeSession>,
    playback: Option<Playback>,
    /// Shared lifecycle, audio focus and overlay pause gates.
    lifecycle: adv_shell::mobile::Lifecycle,
    observers: Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    /// The latest overlay claim applied to the webview's visibility.
    overlay_change: u64,
    touch_mode: adv_shell::mobile::TouchMode,
}

/// Requests a short iOS background execution window so an in-flight save
/// checkpoint finishes flushing to disk even if the app enters the background.
fn begin_background_save_task(app: &AppHandle) -> Option<Box<dyn FnOnce() + Send>> {
    let mtm = MainThreadMarker::new()?;
    let invalid = unsafe { UIBackgroundTaskInvalid };
    let task_id = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(invalid));
    let expire_id = task_id.clone();
    let expiration = RcBlock::new(move || {
        let id = expire_id.swap(invalid, std::sync::atomic::Ordering::AcqRel);
        if id != invalid
            && let Some(mtm) = MainThreadMarker::new()
        {
            UIApplication::sharedApplication(mtm).endBackgroundTask(id);
        }
    });
    let id = UIApplication::sharedApplication(mtm)
        .beginBackgroundTaskWithExpirationHandler(Some(&expiration));
    if id == invalid {
        return None;
    }
    task_id.store(id, std::sync::atomic::Ordering::Release);
    let finish_app = app.clone();
    Some(Box::new(move || {
        let _ = finish_app.run_on_main_thread(move || {
            let id = task_id.swap(invalid, std::sync::atomic::Ordering::AcqRel);
            if id != invalid
                && let Some(mtm) = MainThreadMarker::new()
            {
                UIApplication::sharedApplication(mtm).endBackgroundTask(id);
            }
        });
    }))
}

impl Host {
    fn checkpoint_saves(&self) {
        if let (Some(app), Some(session), Some(game_id), Some(mode)) =
            (&self.app, &self.session, &self.game_id, self.save_mode)
            && mode != crate::saves::MergeMode::Disabled
        {
            let on_done = begin_background_save_task(app);
            crate::play::checkpoint_saves_with_done(
                app.clone(),
                game_id.clone(),
                self.save_set_id.clone(),
                session.save_snapshot(),
                mode,
                self.session_gen,
                on_done,
            );
        }
    }

    fn checkpoint_playtime(&self) {
        if let (Some(app), Some(playtime)) = (&self.app, &self.playtime) {
            let on_done = begin_background_save_task(app);
            playtime.checkpoint(app.clone(), on_done);
        }
    }

    /// The game runs only while active, with audio focus and no overlay pause.
    fn apply_pause(&self) {
        if let Some(session) = &self.session {
            let paused = self.lifecycle.paused();
            session.set_paused(paused);
            if let Some(playtime) = &self.playtime {
                playtime.set_paused(paused);
            }
        }
    }
}

/// Prepares the JIT code pool before anything else starts (IOS-JIT-1). A
/// debugger that launched the app is detached at once, since everything
/// runs several times slower while one is attached; one that attaches
/// later is served from a background thread.
pub fn prepare_jit() {
    fn report(result: Result<(), String>, started: Instant) {
        let telemetry = adv_shell::CodePoolTelemetry::from_runtime_snapshot();
        match result {
            Ok(()) => log::info!(
                "JIT code pool ready in {:?}: {telemetry}",
                started.elapsed()
            ),
            Err(error) => {
                let kind = adv_shell::CodePoolFailure::classify(&error).as_str();
                log::warn!("JIT unavailable [{kind}] ({telemetry}), guests run Tier 0: {error}");
            }
        }
    }
    let started = Instant::now();
    match adv_shell::prepare_code_pool_if_debugged() {
        Some(result) => report(result, started),
        None => {
            std::thread::spawn(move || {
                let timeout = std::time::Duration::from_secs(10);
                report(adv_shell::prepare_code_pool_after_attach(timeout), started);
            });
        }
    }
}

/// The device is an iPad, the only kind with Apple Pencil's double tap and
/// squeeze; read once on the main thread by [`sync_ios_device_name`].
static IPAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the device is an iPad, for the pause menu's Pencil shortcuts.
pub fn is_ipad() -> bool {
    IPAD.load(std::sync::atomic::Ordering::Relaxed)
}

/// Reads `UIDevice.currentDevice.name` on the main thread for default sync
/// identity naming, and whether the device is an iPad.
fn sync_ios_device_name() {
    if MainThreadMarker::new().is_none() {
        return;
    }
    /// `UIUserInterfaceIdiomPad`.
    const IDIOM_PAD: isize = 1;
    let idiom: isize = unsafe {
        let device: *mut AnyObject = msg_send![class!(UIDevice), currentDevice];
        if device.is_null() {
            0
        } else {
            msg_send![device, userInterfaceIdiom]
        }
    };
    IPAD.store(idiom == IDIOM_PAD, std::sync::atomic::Ordering::Relaxed);
    let name: Option<Retained<NSString>> = unsafe {
        let device: *mut AnyObject = msg_send![class!(UIDevice), currentDevice];
        if device.is_null() {
            None
        } else {
            msg_send![device, name]
        }
    };
    if let Some(name) = name {
        crate::save_sync::set_system_device_name(&name.to_string());
    }
}

/// Moves the webview into the game container and follows app activation.
pub fn setup(app: &tauri::App) -> tauri::Result<()> {
    let window = app.get_webview_window("main").unwrap();
    let handle = app.handle().clone();
    window.with_webview(move |native| {
        sync_ios_device_name();
        enable_high_refresh_rate(native.inner().cast());
        // with_webview supplies the retained WKWebView on the main thread.
        let webview = unsafe { &*native.inner().cast::<UIView>() };
        // The launcher and games share tao's root controller. Only games
        // change orientation and defer edge gestures.
        // SAFETY: with_webview provides the live controller on the main thread.
        let controller = native.view_controller().cast::<AnyObject>();
        unsafe {
            let _: () = msg_send![controller, setPrefersStatusBarHidden: true];
        }
        let router = handle.state::<OverlayState>().router.clone();
        let back = handle.clone();
        crate::subtitle_menu::install(webview, handle.clone());
        let container = match GameContainer::new(webview, router, move |edge| {
            // Wake a hidden WebView so it can publish the new overlay.
            HOST.with_borrow_mut(|host| {
                if let Some(container) = &host.container {
                    host.overlay_change = back.state::<OverlayState>().changes();
                    container.set_overlay_visible(true);
                }
            });
            let _ = back.emit("edge_back", edge);
        }) {
            Ok(container) => container,
            Err(error) => {
                log::error!("game container: {error}");
                return;
            }
        };
        let center = NSNotificationCenter::defaultCenter();
        let mut observers = Vec::new();
        for (name, active) in unsafe {
            [
                (UIApplicationDidBecomeActiveNotification, true),
                (UIApplicationWillResignActiveNotification, false),
            ]
        } {
            let block = RcBlock::new(move |_: NonNull<NSNotification>| lifecycle(active));
            observers.push(unsafe {
                center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block)
            });
        }
        {
            let bg_app = handle.clone();
            let block = RcBlock::new(move |_: NonNull<NSNotification>| {
                trim_memory();
                crate::sync_lan::on_background(&bg_app);
            });
            observers.push(unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(UIApplicationDidEnterBackgroundNotification),
                    None,
                    None,
                    &block,
                )
            });
        }
        {
            let block = RcBlock::new(|_: NonNull<NSNotification>| trim_memory());
            observers.push(unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(UIApplicationDidReceiveMemoryWarningNotification),
                    None,
                    None,
                    &block,
                )
            });
        }
        // Audio interruptions are posted off the main thread.
        if let Some(name) = unsafe { AVAudioSessionInterruptionNotification } {
            let block = RcBlock::new(|notification: NonNull<NSNotification>| {
                audio_interruption(unsafe { notification.as_ref() })
            });
            let queue = NSOperationQueue::mainQueue();
            observers.push(unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    None,
                    Some(&queue),
                    &block,
                )
            });
        }
        HOST.with_borrow_mut(|host| {
            host.container = Some(container);
            host.app = Some(handle.clone());
            host.observers = observers;
        });
        crate::gamepad_apple::setup();
        // Games sound like other media, whatever the silent switch says.
        if let Some(playback) = unsafe { AVAudioSessionCategoryPlayback } {
            let session = unsafe { AVAudioSession::sharedInstance() };
            if let Err(error) = unsafe { session.setCategory_error(playback) } {
                log::warn!("audio category: {}", error.localizedDescription());
            }
        }
        // Activation notifications before this point were missed.
        let mtm = MainThreadMarker::new().unwrap();
        let active =
            UIApplication::sharedApplication(mtm).applicationState() == UIApplicationState::Active;
        lifecycle(active);
    })?;
    let handle = app.handle().clone();
    app.state::<OverlayState>().on_change(move |input, change| {
        let visible = input.visible;
        let _ = handle.run_on_main_thread(move || {
            HOST.with_borrow_mut(|host| {
                if change > host.overlay_change {
                    host.overlay_change = change;
                    if let Some(container) = &host.container {
                        container.set_overlay_visible(visible);
                        container.focus_keyboard();
                    }
                }
            })
        });
    });
    Ok(())
}

/// Disables WebKit's default 60fps rendering cap on ProMotion iPhones, iPads,
/// and external high-refresh displays. Guarded with `respondsToSelector:` so
/// future iOS versions remain a safe no-op.
fn enable_high_refresh_rate(wk: *mut AnyObject) {
    // SAFETY: `wk` is Tauri's main-thread `WKWebView`, and every private WebKit
    // selector is verified via `respondsToSelector:` before sending.
    unsafe {
        if wk.is_null() {
            return;
        }
        let config: *mut AnyObject = msg_send![wk, configuration];
        if config.is_null() {
            return;
        }
        let prefs: *mut AnyObject = msg_send![config, preferences];
        if prefs.is_null() {
            return;
        }
        let set_sel = sel!(_setEnabled:forFeature:);
        let can_set: bool = msg_send![prefs, respondsToSelector: set_sel];
        if !can_set {
            return;
        }
        let features_sel = sel!(_features);
        let prefs_class: *const AnyClass = msg_send![prefs, class];
        let features: *mut AnyObject = if !prefs_class.is_null() && {
            let ok: bool = msg_send![prefs_class, respondsToSelector: features_sel];
            ok
        } {
            msg_send![prefs_class, _features]
        } else {
            let ok: bool = msg_send![prefs, respondsToSelector: features_sel];
            if !ok {
                return;
            }
            msg_send![prefs, _features]
        };
        if features.is_null() {
            return;
        }
        let count: usize = msg_send![features, count];
        let target = ns_string!("PreferPageRenderingUpdatesNear60FPSEnabled");
        for i in 0..count {
            let feature: *mut AnyObject = msg_send![features, objectAtIndex: i];
            if feature.is_null() {
                continue;
            }
            let has_key: bool = msg_send![feature, respondsToSelector: sel!(key)];
            if !has_key {
                continue;
            }
            let key: *mut AnyObject = msg_send![feature, key];
            if key.is_null() {
                continue;
            }
            let matches: bool = msg_send![key, isEqualToString: target];
            if matches {
                let _: () = msg_send![prefs, _setEnabled: Bool::NO, forFeature: feature];
                break;
            }
        }
    }
}

fn trim_memory() {
    HOST.with_borrow(|host| {
        if let Some(session) = &host.session {
            session.trim_memory();
        }
    });
}

fn lifecycle(active: bool) {
    if active {
        sync_ios_device_name();
        claim_audio();
    }
    let resume_app = HOST.with_borrow_mut(|host| {
        if !active {
            host.checkpoint_saves();
        }
        host.lifecycle.set_resumed(active);
        if let Some(session) = &host.session {
            session.set_active(active);
        }
        host.apply_pause();
        if !active {
            host.checkpoint_playtime();
        }
        if active { host.app.clone() } else { None }
    });
    if let Some(app) = resume_app {
        crate::sync_lan::on_foreground(&app);
    }
}

/// Activates the audio session; audio focus follows whether it is ours. Its
/// activation also ends an interruption the system never reported ending,
/// such as another app's playback.
fn claim_audio() {
    let session = unsafe { AVAudioSession::sharedInstance() };
    let focused = match unsafe { session.setActive_error(true) } {
        Ok(()) => true,
        Err(error) => {
            log::warn!("audio session: {}", error.localizedDescription());
            false
        }
    };
    HOST.with_borrow_mut(|host| {
        host.lifecycle.set_audio_focus(focused);
        host.apply_pause();
    });
}

fn audio_interruption(notification: &NSNotification) {
    let began = notification
        .userInfo()
        .and_then(|info| unsafe { info.objectForKey(AVAudioSessionInterruptionTypeKey?) })
        .is_some_and(|kind| {
            let kind: usize = unsafe { msg_send![&*kind, unsignedIntegerValue] };
            kind == AVAudioSessionInterruptionType::Began.0
        });
    if began {
        HOST.with_borrow_mut(|host| {
            host.lifecycle.set_audio_focus(false);
            host.apply_pause();
            host.checkpoint_playtime();
        });
    } else {
        claim_audio();
    }
}

/// Keeps the screen awake and holds landscape while a game runs.
fn set_game_mode(active: bool) {
    if let Some(mtm) = MainThreadMarker::new() {
        UIApplication::sharedApplication(mtm).setIdleTimerDisabled(active);
    }
    HOST.with_borrow(|host| {
        if let Some(container) = &host.container {
            hold_landscape(container, active);
        }
    });
}

/// Limits tao's root view controller to landscape, or to all orientations
/// but upside down, and asks the scene to rotate now: iOS 16 and later only
/// rotate when asked. A game also defers edge gestures.
fn hold_landscape(view: &UIView, landscape: bool) {
    // UIInterfaceOrientationMaskLandscape, or AllButUpsideDown.
    let mask: usize = if landscape { 24 } else { 26 };
    // SAFETY: main-thread UIKit calls; the window, its root controller (tao's,
    // which declares the orientation property) and its scene are live.
    unsafe {
        let window: *mut AnyObject = msg_send![view, window];
        let Some(window) = window.as_ref() else {
            return;
        };
        let controller: *mut AnyObject = msg_send![window, rootViewController];
        let Some(controller) = controller.as_ref() else {
            return;
        };
        let _: () = msg_send![controller, setSupportedInterfaceOrientations: mask];
        let _: () = msg_send![controller, setNeedsUpdateOfSupportedInterfaceOrientations];
        // tao's setters request the appearance updates themselves.
        // Auto-hiding makes every touch reveal the indicator and suppresses
        // edge deferral. Keep it dim during play, with a second swipe needed
        // to activate system gestures, as in Moonlight's touch controls.
        let _: () = msg_send![controller, setPrefersHomeIndicatorAutoHidden: false];
        let edges: usize = if landscape { 15 } else { 0 };
        let _: () = msg_send![controller, setPreferredScreenEdgesDeferringSystemGestures: edges];
        let scene: *mut AnyObject = msg_send![window, windowScene];
        let Some(scene) = scene.as_ref() else {
            return;
        };
        let preferences: Allocated<AnyObject> =
            msg_send![class!(UIWindowSceneGeometryPreferencesIOS), alloc];
        let preferences: Retained<AnyObject> =
            msg_send![preferences, initWithInterfaceOrientations: mask];
        let _: () = msg_send![
            scene,
            requestGeometryUpdateWithPreferences: &*preferences,
            errorHandler: std::ptr::null::<block2::Block<dyn Fn(NonNull<AnyObject>)>>()
        ];
    }
}

/// Runs `f` on the main thread and waits for its answer.
async fn on_ui<R: Send + 'static>(
    app: &AppHandle,
    f: impl FnOnce() -> Result<R, String> + Send + 'static,
) -> Result<R, String> {
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    app.run_on_main_thread(move || {
        let _ = reply.send(f());
    })
    .map_err(|error| error.to_string())?;
    tauri::async_runtime::spawn_blocking(move || result.recv().map_err(|e| e.to_string())?)
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub fn set_launcher_back(app: AppHandle, enabled: bool) -> Result<(), String> {
    app.run_on_main_thread(move || {
        HOST.with_borrow(|host| {
            if let Some(container) = &host.container {
                container.set_launcher_back(enabled);
            }
        });
    })
    .map_err(|error| error.to_string())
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
    let mut launch = playback.launch(window.app_handle(), &id)?;
    let folder = window
        .storage()
        .prepare_folder(launch.exe.parent().unwrap())
        .await?;
    launch.exe = folder.join(launch.exe.file_name().unwrap());
    let script = playback.script();
    let exe_for_saves = launch.exe.clone();
    let (options, console, save_mode) = playback.prepare(window.app_handle(), &id, launch).await?;
    let (save_set_id, revert_to_set_id) = if save_mode == crate::saves::MergeMode::MainGame {
        crate::save_sets::prepare_for_launch(window.app_handle(), &id, exe_for_saves).await?
    } else {
        (None, None)
    };
    let host_window = window.clone();
    on_ui(window.app_handle(), move || {
        HOST.with_borrow_mut(|host| {
            if host.session.is_some() {
                return Err("a game is already running".into());
            }
            let container = host.container.clone().ok_or("the game view is not ready")?;
            let bounds = container.bounds().size;
            let scale = container.contentScaleFactor();
            let view = GameView::new(
                (bounds.width * scale) as u32,
                (bounds.height * scale) as u32,
            )?;
            let mobile = crate::mobile_view::listener(host_window.clone(), |_, _| {});
            let wake_app = host_window.app_handle().clone();
            view.set_listener(Box::new(move |event| {
                if event == ViewEvent::Radial(RadialInput::Unprepare) {
                    // Back to what the overlay last published.
                    HOST.with(|cell| {
                        if let Ok(host) = cell.try_borrow()
                            && let Some(container) = &host.container
                        {
                            let state = wake_app.state::<OverlayState>();
                            container.set_overlay_visible(state.router().input().visible);
                        }
                    });
                }
                let wake = match &event {
                    adv_shell::window::ViewEvent::Keyboard => true,
                    adv_shell::window::ViewEvent::PenShortcut { .. } => true,
                    adv_shell::window::ViewEvent::Radial(
                        RadialInput::Prepare | RadialInput::OpenAt { .. },
                    ) => true,
                    adv_shell::window::ViewEvent::Dialogs(set) => {
                        set.dialogs.iter().any(|dialog| dialog.visible)
                    }
                    adv_shell::window::ViewEvent::Menu(bar) => bar.popup.is_some(),
                    _ => false,
                };
                if wake {
                    HOST.with(|cell| {
                        if let Ok(mut host) = cell.try_borrow_mut() {
                            let host = &mut *host;
                            if let Some(container) = &host.container {
                                host.overlay_change = wake_app.state::<OverlayState>().changes();
                                container.set_overlay_visible(true);
                            }
                        }
                    });
                }
                mobile(event);
            }));
            view.set_touch_mode(host.touch_mode);
            container.set_game(Some(&view));
            host.view = Some(view.clone());
            let finished_window = host_window.clone();
            let game_id_for_host = id.clone();
            let session_gen = crate::play::next_session_gen();
            let playtime = crate::play::PlaytimeSession::new(id.clone(), session_gen, script);
            let finished_playtime = playtime.clone();
            let save_set_for_host = save_set_id.clone();
            let session = Session::new_with_execution(
                view,
                options,
                Box::new(move |result| {
                    // Dropped after the borrow: teardown must not run inside it.
                    let ended = HOST.with_borrow_mut(|host| {
                        host.playback.take();
                        host.playtime.take();
                        host.game_id = None;
                        host.save_mode = None;
                        host.save_set_id = None;
                        if let Some(container) = &host.container {
                            container.set_game(None);
                        }
                        (host.session.take(), host.view.take())
                    });
                    drop(ended);
                    crate::gamepad::on_pause_or_stop();
                    set_game_mode(false);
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
            );
            let session = match session {
                Ok(session) => session,
                Err(error) => {
                    container.set_game(None);
                    host.view.take();
                    return Err(error);
                }
            };
            session.set_active(host.lifecycle.foreground());
            session.set_upscaler(filter);
            playback.apply(&session)?;
            // A script runs behind the run page until it shows something.
            if script {
                let shown_window = host_window.clone();
                let shown_id = game_id_for_host.clone();
                session.observe_shown(move || {
                    crate::play::shown(&shown_window, &shown_id);
                    let _ = shown_window.run_on_main_thread(|| set_game_mode(true));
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
            host.lifecycle.set_overlay_pause(false);
            host.apply_pause();
            Ok(())
        })?;
        if !script {
            set_game_mode(true);
        }
        Ok(())
    })
    .await
}

/// Asks the running game to close, or forces it.
#[tauri::command]
pub async fn stop_game(window: WebviewWindow, force: bool) -> Result<(), String> {
    if force {
        crate::network::abandon();
    }
    on_ui(window.app_handle(), move || {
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
    on_ui(window.app_handle(), move || {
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
    on_ui(window.app_handle(), move || {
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
    on_ui(window.app_handle(), move || {
        with_session(|_, session| session.post_text(&text))
    })
    .await
}

/// Pause or resume the running game while the overlay's pause menu or report is open.
#[tauri::command]
pub async fn pause_game(window: WebviewWindow, paused: bool) -> Result<(), String> {
    on_ui(window.app_handle(), move || {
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
    let pending = on_ui(window.app_handle(), move || {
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
    let changed = on_ui(window.app_handle(), move || {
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
    let pending = on_ui(window.app_handle(), move || {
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
    on_ui(window.app_handle(), move || {
        with_session(|_, session| session.set_subtitles(sink))
    })
    .await
}

#[tauri::command]
pub async fn game_set_subtitle_delay(window: WebviewWindow, delay_ms: u16) -> Result<(), String> {
    on_ui(window.app_handle(), move || {
        with_session(|_, session| session.set_subtitle_delay(delay_ms))
    })
    .await
}

#[tauri::command]
pub async fn game_set_text_hook(window: WebviewWindow, code: String) -> Result<(), String> {
    let pending = on_ui(window.app_handle(), move || {
        with_session(|_, session| session.set_text_hook(code))
    })
    .await?;
    crate::play::hook_changed(pending).await
}

#[tauri::command]
pub async fn set_game_filter(window: WebviewWindow, filter: String) -> Result<(), String> {
    let filter = crate::play::upscaler(&filter)?;
    on_ui(window.app_handle(), move || {
        with_session(|_, session| session.set_upscaler(filter))
    })
    .await
}

#[tauri::command]
pub async fn set_game_playback(window: WebviewWindow, playback: Playback) -> Result<(), String> {
    on_ui(window.app_handle(), move || {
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
    on_ui(window.app_handle(), || {
        Ok(with_session(|_, session| session.fps()).unwrap_or(0.0))
    })
    .await
}

/// Whether the game has shown its first frame; the overlay waits for it.
#[tauri::command]
pub async fn game_presented(window: WebviewWindow) -> Result<bool, String> {
    on_ui(window.app_handle(), || {
        Ok(with_session(|_, session| session.presented()).unwrap_or(false))
    })
    .await
}

/// The performance overlay's frame graph: milliseconds between the presents
/// of the last second.
#[tauri::command]
pub async fn game_frames(window: WebviewWindow) -> Result<Vec<f32>, String> {
    on_ui(window.app_handle(), || {
        Ok(with_session(|_, session| session.frame_intervals()).unwrap_or_default())
    })
    .await
}

/// Direct touch or the trackpad cursor, kept for later games (AND-APP-14).
#[tauri::command]
pub async fn set_touch_mode(window: WebviewWindow, mode: String) -> Result<(), String> {
    let mode = crate::mobile_view::touch_mode(&mode)?;
    on_ui(window.app_handle(), move || {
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
    on_ui(window.app_handle(), move || {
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
    on_ui(window.app_handle(), move || {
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
    on_ui(window.app_handle(), move || {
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
/// button would click again.
#[tauri::command]
pub async fn game_radial_closed(window: WebviewWindow) -> Result<(), String> {
    on_ui(window.app_handle(), move || {
        HOST.with_borrow(|host| {
            if let Some(view) = &host.view {
                view.radial_closed();
            }
        });
        Ok(())
    })
    .await
}

/// Plays the pen's own haptic for the quick radial: Apple Pencil Pro's on
/// iOS, the device's own on Android.
#[tauri::command]
pub async fn pen_feedback(window: WebviewWindow, completed: bool) -> Result<(), String> {
    on_ui(window.app_handle(), move || {
        HOST.with_borrow(|host| {
            if let Some(view) = &host.view {
                view.pen_feedback(completed);
            }
        });
        Ok(())
    })
    .await
}

/// The overlay's wheel keys, in whole notches.
#[tauri::command]
pub async fn game_wheel(window: WebviewWindow, notches: i32) -> Result<(), String> {
    on_ui(window.app_handle(), move || {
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

pub(crate) fn wake_overlay() {
    HOST.with_borrow_mut(|host| {
        if let Some(container) = &host.container {
            if let Some(app) = &host.app {
                host.overlay_change = app.state::<OverlayState>().changes();
            }
            container.set_overlay_visible(true);
        }
    });
}

/// Runs `f` on the thread that owns [`HOST`] (UIKit's main thread on iOS).
pub(crate) fn run_on_host_thread(app: &AppHandle, f: impl FnOnce() + Send + 'static) {
    let _ = app.run_on_main_thread(f);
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
