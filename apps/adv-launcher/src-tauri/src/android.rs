//! JNI bridge for MainActivity and GameContainer (AND-APP-12).
//!
//! The callbacks run on the UI thread and forward to `game` (AND-APP-13).
//! Surface handles are borrowed only for the call, then released. A receiver
//! retaining a window must acquire its own reference. Touch actions are Android
//! DOWN (0), UP (1), MOVE (2), CANCEL (3), with coordinates in view pixels.
//! Kotlin captures one Router target per pointer. Before Tauri setup,
//! new presses belong to the webview; afterwards they use its OverlayState.
//! `set_game_mode(app, active)` and `reveal_folder` call MainActivity on the
//! webview thread.

use crate::overlay::OverlayState;
use adv_shell::mobile::{Insets, Occlusion, Rect};
use adv_shell::overlay::Target;
use jni::objects::{GlobalRef, JFloatArray, JObject, JValue};
use jni::sys::{jboolean, jfloat, jfloatArray, jint};
use jni::{JNIEnv, JavaVM};
use ndk_sys::ANativeWindow;
use std::ptr::NonNull;
use std::sync::{Mutex, OnceLock};
use tauri::{AppHandle, Emitter, Manager};

static APP: OnceLock<AppHandle> = OnceLock::new();
/// MainActivity, for the trackpad cursor; set by `nativeScreen`.
static ACTIVITY: Mutex<Option<(JavaVM, GlobalRef)>> = Mutex::new(None);

pub(crate) fn setup(app: AppHandle) {
    let _ = APP.set(app);
}

/// Switches orientation, system bars, screen wakefulness and audio focus.
pub fn set_game_mode(app: &AppHandle, active: bool) -> tauri::Result<()> {
    set_activity_flag(app, "setGameMode", active)
}

/// Runs `prepare` on the activity UI thread and enters game mode if it returns
/// `true`. Used when a hidden script shows a window so audio-focus gating is
/// armed right before `setGameMode(true)` requests focus.
pub fn enter_game_mode_if(
    app: &AppHandle,
    prepare: impl FnOnce() -> bool + Send + 'static,
) -> tauri::Result<()> {
    app.get_webview_window("main")
        .ok_or(tauri::Error::WebviewNotFound)?
        .with_webview(move |webview| {
            webview.jni_handle().exec(move |env, activity, _| {
                if !prepare() {
                    return;
                }
                if let Err(error) = env.call_method(
                    activity,
                    "setGameMode",
                    "(Z)V",
                    &[JValue::Bool(true.into())],
                ) {
                    log::error!("setGameMode: {error}");
                }
            });
        })
}

#[tauri::command]
pub fn set_launcher_back(app: AppHandle, enabled: bool) -> Result<(), String> {
    set_activity_flag(&app, "setLauncherBack", enabled).map_err(|error| error.to_string())
}

fn set_activity_flag(app: &AppHandle, method: &'static str, enabled: bool) -> tauri::Result<()> {
    app.get_webview_window("main")
        .ok_or(tauri::Error::WebviewNotFound)?
        .with_webview(move |webview| {
            webview.jni_handle().exec(move |env, activity, _| {
                if let Err(error) =
                    env.call_method(activity, method, "(Z)V", &[JValue::Bool(enabled.into())])
                {
                    log::error!("{method}: {error}");
                }
            });
        })
}

/// Opens drive C: of the Wine prefix, which `DriveProvider` serves, in the
/// system Files app.
pub fn reveal_drive(app: &AppHandle) -> Result<(), String> {
    app.get_webview_window("main")
        .ok_or("no main window")?
        .with_webview(move |webview| {
            webview.jni_handle().exec(move |env, activity, _| {
                match env
                    .call_method(activity, "revealDrive", "()Z", &[])
                    .and_then(|shown| shown.z())
                {
                    Ok(true) => {}
                    Ok(false) => log::error!("revealDrive: no system Files app"),
                    Err(error) => log::error!("revealDrive: {error}"),
                }
            });
        })
        .map_err(|e| e.to_string())
}

/// Opens a folder on an external-storage volume.
pub(crate) async fn reveal_folder(app: &AppHandle, folder: &std::path::Path) -> Result<(), String> {
    if crate::library::android_external_volume(folder).is_none() {
        return Err("only folders in shared storage can be shown".into());
    }
    reveal_directory(app, folder, "revealFolder").await
}

/// Opens a folder under Hitode's managed Files root.
pub(crate) async fn reveal_import(
    app: &AppHandle,
    relative: &std::path::Path,
) -> Result<(), String> {
    reveal_directory(app, relative, "revealImport").await
}

async fn reveal_directory(
    app: &AppHandle,
    relative: &std::path::Path,
    method: &'static str,
) -> Result<(), String> {
    call_activity(
        app,
        relative.to_str().ok_or("Invalid folder name")?.to_owned(),
        method,
        "No system Files app can open this folder",
    )
    .await
}

#[tauri::command]
pub(crate) async fn open_issue_in_browser(app: AppHandle, url: String) -> Result<(), String> {
    if !url.starts_with("https://github.com/hitode-project/hitode/issues/new?") {
        return Err("Invalid issue URL".into());
    }
    call_activity(
        &app,
        url,
        "openIssueInBrowser",
        "No browser can open the issue",
    )
    .await
}

async fn call_activity(
    app: &AppHandle,
    value: String,
    method: &'static str,
    unavailable: &'static str,
) -> Result<(), String> {
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    app.get_webview_window("main")
        .ok_or("no main window")?
        .with_webview(move |webview| {
            webview.jni_handle().exec(move |env, activity, _| {
                let shown = env
                    .new_string(&value)
                    .and_then(|argument| {
                        env.call_method(
                            activity,
                            method,
                            "(Ljava/lang/String;)Z",
                            &[JValue::Object(&argument)],
                        )?
                        .z()
                    })
                    .map_err(|e| e.to_string())
                    .and_then(|shown| {
                        if shown {
                            Ok(())
                        } else {
                            Err(unavailable.into())
                        }
                    });
                let _ = reply.send(shown);
            });
        })
        .map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || result.recv().map_err(|e| e.to_string())?)
        .await
        .map_err(|e| e.to_string())?
}

/// Shows the trackpad cursor at a point of the game surface, in pixels, or
/// hides it. Runs on the UI thread, which the JVM already attached.
pub(crate) fn set_cursor(point: Option<(f32, f32)>) {
    let activity = ACTIVITY.lock().unwrap();
    let Some((vm, activity)) = activity.as_ref() else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };
    let (x, y) = point.unwrap_or_default();
    if let Err(error) = env.call_method(
        activity,
        "setCursor",
        "(ZFF)V",
        &[
            JValue::Bool(point.is_some().into()),
            JValue::Float(x),
            JValue::Float(y),
        ],
    ) {
        log::error!("setCursor: {error}");
    }
}

/// Registers the `_hitode-sync._tcp.` NSD service on MainActivity (foreground only).
pub(crate) fn register_lan_service(
    port: u16,
    device_id: &str,
    fingerprint: &str,
    device_name: &str,
    platform: &str,
) {
    let activity = ACTIVITY.lock().unwrap();
    let Some((vm, activity)) = activity.as_ref() else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };
    let (Ok(j_id), Ok(j_fp), Ok(j_name), Ok(j_plat)) = (
        env.new_string(device_id),
        env.new_string(fingerprint),
        env.new_string(device_name),
        env.new_string(platform),
    ) else {
        return;
    };
    if let Err(error) = env.call_method(
        activity,
        "registerLanSyncService",
        "(ILjava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
        &[
            JValue::Int(i32::from(port)),
            JValue::Object(&j_id),
            JValue::Object(&j_fp),
            JValue::Object(&j_name),
            JValue::Object(&j_plat),
        ],
    ) {
        log::error!("registerLanSyncService: {error}");
    }
}

/// Unregisters the `_hitode-sync._tcp.` NSD service on MainActivity.
pub(crate) fn unregister_lan_service() {
    let activity = ACTIVITY.lock().unwrap();
    let Some((vm, activity)) = activity.as_ref() else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };
    if let Err(error) = env.call_method(activity, "unregisterLanSyncService", "()V", &[]) {
        log::error!("unregisterLanSyncService: {error}");
    }
}

/// Discovers nearby `_hitode-sync._tcp.` services via Android's `NsdManager`.
pub(crate) fn discover_lan_peers_json(timeout_ms: u32) -> String {
    let (vm, activity) = {
        let guard = ACTIVITY.lock().unwrap();
        let Some((vm, act)) = guard.as_ref() else {
            return "[]".into();
        };
        // Clone global ref while dropping lock before blocking NSD discovery.
        let Ok(env) = vm.attach_current_thread() else {
            return "[]".into();
        };
        let Ok(cloned) = env.new_global_ref(act.as_obj()) else {
            return "[]".into();
        };
        let Ok(vm_copy) = env.get_java_vm() else {
            return "[]".into();
        };
        (vm_copy, cloned)
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return "[]".into();
    };
    let Ok(val) = env.call_method(
        activity.as_obj(),
        "discoverLanSyncPeers",
        "(I)Ljava/lang/String;",
        &[JValue::Int(timeout_ms.min(4000) as i32)],
    ) else {
        return "[]".into();
    };
    let Ok(obj) = val.l() else {
        return "[]".into();
    };
    if obj.is_null() {
        return "[]".into();
    }
    let jstr = jni::objects::JString::from(obj);
    env.get_string(&jstr)
        .map(|s| s.into())
        .unwrap_or_else(|_| "[]".into())
}

fn with_surface(
    env: &JNIEnv<'_>,
    surface: &JObject<'_>,
    width: jint,
    height: jint,
    forward: fn(NonNull<ANativeWindow>, u32, u32),
) {
    // SAFETY: JNI supplies a live Surface and environment for this callback.
    let window = unsafe {
        ndk_sys::ANativeWindow_fromSurface(
            env.get_native_interface().cast(),
            surface.as_raw().cast(),
        )
    };
    if let Some(window) = NonNull::new(window) {
        forward(window, width as u32, height as u32);
        // SAFETY: fromSurface acquired this reference; forward only borrows it.
        unsafe { ndk_sys::ANativeWindow_release(window.as_ptr()) };
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeSurfaceCreated(
    env: JNIEnv<'_>,
    _activity: JObject<'_>,
    surface: JObject<'_>,
    width: jint,
    height: jint,
) {
    with_surface(&env, &surface, width, height, forward_surface_created);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeSurfaceChanged(
    env: JNIEnv<'_>,
    _activity: JObject<'_>,
    surface: JObject<'_>,
    width: jint,
    height: jint,
) {
    with_surface(&env, &surface, width, height, forward_surface_changed);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeSurfaceDestroyed(
    env: JNIEnv<'_>,
    _activity: JObject<'_>,
    surface: JObject<'_>,
    width: jint,
    height: jint,
) {
    with_surface(&env, &surface, width, height, forward_surface_destroyed);
}

/// The container's size, display cutouts as (x, y, width, height) runs,
/// largest corner radius and mandatory gesture insets (top, right, bottom,
/// left), all in dp. Returns where the game surface goes, in dp.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeScreen(
    mut env: JNIEnv<'_>,
    activity: JObject<'_>,
    width: jfloat,
    height: jfloat,
    cutouts: JFloatArray<'_>,
    corner_radius: jfloat,
    gestures: JFloatArray<'_>,
    density: jfloat,
) -> jfloatArray {
    let floats = |env: &mut JNIEnv<'_>, array: &JFloatArray<'_>| {
        let mut values = vec![0.0; env.get_array_length(array).unwrap_or(0) as usize];
        let _ = env.get_float_array_region(array, 0, &mut values);
        values.into_iter().map(f64::from).collect::<Vec<_>>()
    };
    let cutouts = floats(&mut env, &cutouts)
        .as_chunks::<4>()
        .0
        .iter()
        .map(|r| Rect {
            x: r[0],
            y: r[1],
            width: r[2],
            height: r[3],
        })
        .collect();
    let gestures = match floats(&mut env, &gestures)[..] {
        [top, right, bottom, left] => Insets {
            top,
            right,
            bottom,
            left,
        },
        _ => Insets::default(),
    };
    if let (Ok(vm), Ok(activity)) = (env.get_java_vm(), env.new_global_ref(activity)) {
        *ACTIVITY.lock().unwrap() = Some((vm, activity));
    }
    let area = crate::game::screen(
        f64::from(width),
        f64::from(height),
        Occlusion {
            cutouts,
            corner_radius: f64::from(corner_radius),
            gestures,
        },
        f64::from(density),
    );
    let values = [area.x, area.y, area.width, area.height].map(|v| v as f32);
    let Ok(array) = env.new_float_array(4) else {
        return std::ptr::null_mut();
    };
    let _ = env.set_float_array_region(&array, 0, &values);
    array.into_raw()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeRouteTouch(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
    x: jfloat,
    y: jfloat,
) -> jboolean {
    APP.get()
        .is_some_and(|app| {
            app.state::<OverlayState>()
                .router()
                .input()
                .target_at(f64::from(x), f64::from(y))
                == Target::Game
        })
        .into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeTouch(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
    pointer: jint,
    action: jint,
    x: jfloat,
    y: jfloat,
) {
    forward_touch(pointer, action, x, y);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativePause(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
) {
    forward_pause();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeBack(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
    edge: jint,
) {
    let side = match edge {
        0 => Some("left"),
        1 => Some("right"),
        _ => None,
    };
    if let Some(app) = APP.get() {
        let _ = app.emit("edge_back", side);
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeResume(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
) {
    forward_resume();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeTrimMemory(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
) {
    crate::game::trim_memory();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeAudioFocus(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
    active: jboolean,
) {
    forward_audio_focus(active != 0);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeAudioDuck(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
    ducked: jboolean,
) {
    crate::game::audio_duck(ducked != 0);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeAudioBecomingNoisy(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
) {
    if crate::game::audio_becoming_noisy()
        && let Some(app) = APP.get()
    {
        let _ = app.emit("pause", ());
    }
}

fn forward_surface_created(window: NonNull<ANativeWindow>, width: u32, height: u32) {
    crate::game::surface(Some(window), width, height);
}

fn forward_surface_changed(window: NonNull<ANativeWindow>, width: u32, height: u32) {
    crate::game::surface(Some(window), width, height);
}

fn forward_surface_destroyed(_window: NonNull<ANativeWindow>, _width: u32, _height: u32) {
    crate::game::surface(None, 0, 0);
}

fn forward_touch(pointer: i32, action: i32, x: f32, y: f32) {
    crate::game::touch(pointer, action, x, y);
}

fn forward_pause() {
    crate::game::lifecycle(false);
}

fn forward_resume() {
    crate::game::lifecycle(true);
}

fn forward_audio_focus(active: bool) {
    crate::game::audio_focus(active);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeGamepadConnected(
    mut env: JNIEnv<'_>,
    _activity: JObject<'_>,
    id: jni::objects::JString<'_>,
    name: jni::objects::JString<'_>,
    style: jint,
) {
    let Ok(id) = env.get_string(&id) else {
        return;
    };
    let Ok(name) = env.get_string(&name) else {
        return;
    };
    let style = match style {
        1 => adv_shell::gamepad::GamepadStyle::PlayStation,
        2 => adv_shell::gamepad::GamepadStyle::Switch,
        _ => adv_shell::gamepad::GamepadStyle::Xbox,
    };
    crate::gamepad::on_device_connected(id.into(), name.into(), style);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeGamepadDisconnected(
    mut env: JNIEnv<'_>,
    _activity: JObject<'_>,
    id: jni::objects::JString<'_>,
) {
    let Ok(id) = env.get_string(&id) else {
        return;
    };
    let id: String = id.into();
    crate::gamepad::on_device_disconnected(&id);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeGamepadButton(
    mut env: JNIEnv<'_>,
    _activity: JObject<'_>,
    id: jni::objects::JString<'_>,
    button_idx: jint,
    down: jboolean,
) {
    let Ok(id) = env.get_string(&id) else {
        return;
    };
    let Some(&button) = usize::try_from(button_idx)
        .ok()
        .and_then(|i| adv_shell::gamepad::GamepadButton::ALL.get(i))
    else {
        return;
    };
    let id: String = id.into();
    crate::gamepad::on_button(&id, button, down != 0);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeGamepadStick(
    mut env: JNIEnv<'_>,
    _activity: JObject<'_>,
    id: jni::objects::JString<'_>,
    right_stick: jboolean,
    x: jfloat,
    y: jfloat,
) -> jboolean {
    let Ok(id) = env.get_string(&id) else {
        return 0;
    };
    let id: String = id.into();
    crate::gamepad::on_stick(&id, right_stick != 0, x, y).into()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeGamepadTick(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
) -> jboolean {
    crate::gamepad::on_tick().into()
}
