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
use jni::sys::{jboolean, jfloat, jfloatArray, jint, jlong};
use jni::{JNIEnv, JavaVM};
use ndk_sys::ANativeWindow;
use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

static APP: OnceLock<AppHandle> = OnceLock::new();
/// MainActivity, for the trackpad cursor and UI-thread LAN NSD replay; set by `nativeScreen`/`nativeResume`.
static ACTIVITY: Mutex<Option<(Arc<JavaVM>, GlobalRef)>> = Mutex::new(None);
/// Desired LAN NSD registration persisted across startup races and Activity recreation.
static DESIRED_LAN_SERVICE: Mutex<DesiredLanService> = Mutex::new(DesiredLanService {
    spec: None,
    delivered: false,
    generation: 0,
});
static NEXT_LAN_SCAN_ID: AtomicI64 = AtomicI64::new(1);
static PENDING_LAN_SCANS: LazyLock<Mutex<HashMap<i64, SyncSender<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone, PartialEq, Eq)]
struct LanServiceSpec {
    port: u16,
    device_id: String,
    fingerprint: String,
    device_name: String,
    platform: String,
}

struct DesiredLanService {
    spec: Option<LanServiceSpec>,
    delivered: bool,
    generation: u64,
}

struct PendingLanScanGuard(i64);

impl Drop for PendingLanScanGuard {
    fn drop(&mut self) {
        PENDING_LAN_SCANS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.0);
    }
}

fn finish_lan_scan(scan_id: i64, json: String) {
    let sender = PENDING_LAN_SCANS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&scan_id);
    if let Some(tx) = sender {
        let _ = tx.try_send(json);
    }
}

fn fail_all_lan_scans() {
    let pending: Vec<SyncSender<String>> = {
        let mut map = PENDING_LAN_SCANS.lock().unwrap_or_else(|p| p.into_inner());
        map.drain().map(|(_, tx)| tx).collect()
    };
    for tx in pending {
        let _ = tx.try_send("[]".into());
    }
}

/// Logs and clears any pending Java exception so ART never aborts on subsequent
/// JNI calls.
fn clear_jni_exception(env: &mut JNIEnv<'_>, context: &str) {
    if env.exception_check().unwrap_or(false) {
        log::error!("{context}: clearing pending Java exception");
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
}

/// Schedules `f` onto MainActivity's UI thread via Wry's JNI pipe, avoiding
/// manual `AttachCurrentThread`/`DetachCurrentThread` on Tokio blocking threads.
fn dispatch_on_ui_thread(
    context: &'static str,
    f: impl FnOnce(&mut JNIEnv<'_>, &JObject<'_>) + Send + 'static,
) -> bool {
    let Some(app) = APP.get() else {
        return false;
    };
    let Some(window) = app.get_webview_window("main") else {
        return false;
    };
    window
        .with_webview(move |webview| {
            webview.jni_handle().exec(move |env, activity, _| {
                f(env, activity);
                clear_jni_exception(env, context);
            });
        })
        .is_ok()
}

fn new_jstring<'local>(
    env: &mut JNIEnv<'local>,
    value: &str,
    context: &str,
) -> Option<jni::objects::JString<'local>> {
    match env.new_string(value) {
        Ok(s) => Some(s),
        Err(error) => {
            log::error!("{context}: new_string: {error}");
            clear_jni_exception(env, context);
            None
        }
    }
}

fn call_register_lan_service(
    env: &mut JNIEnv<'_>,
    activity: &JObject<'_>,
    spec: &LanServiceSpec,
) -> bool {
    let Some(j_id) = new_jstring(env, &spec.device_id, "registerLanSyncService:id") else {
        return false;
    };
    let Some(j_fp) = new_jstring(env, &spec.fingerprint, "registerLanSyncService:fp") else {
        return false;
    };
    let Some(j_name) = new_jstring(env, &spec.device_name, "registerLanSyncService:name") else {
        return false;
    };
    let Some(j_plat) = new_jstring(env, &spec.platform, "registerLanSyncService:platform") else {
        return false;
    };
    if let Err(error) = env.call_method(
        activity,
        "registerLanSyncService",
        "(ILjava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
        &[
            JValue::Int(i32::from(spec.port)),
            JValue::Object(&j_id),
            JValue::Object(&j_fp),
            JValue::Object(&j_name),
            JValue::Object(&j_plat),
        ],
    ) {
        log::error!("registerLanSyncService: {error}");
        clear_jni_exception(env, "registerLanSyncService");
        return false;
    }
    true
}

fn call_unregister_lan_service(env: &mut JNIEnv<'_>, activity: &JObject<'_>) {
    if let Err(error) = env.call_method(activity, "unregisterLanSyncService", "()V", &[]) {
        log::error!("unregisterLanSyncService: {error}");
        clear_jni_exception(env, "unregisterLanSyncService");
    }
}

/// Applies the latest `DESIRED_LAN_SERVICE` on the Android UI thread.
/// Always called on the UI Looper thread (from `nativeScreen`/`nativeResume`
/// or Wry's `MainPipe`), so registration/unregistration updates are naturally serialized.
fn apply_desired_lan_service_on_ui_thread(
    env: &mut JNIEnv<'_>,
    activity: &JObject<'_>,
    force_replay: bool,
) {
    let action = {
        let desired = DESIRED_LAN_SERVICE
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if !force_replay && desired.delivered {
            None
        } else {
            Some((desired.generation, desired.spec.clone()))
        }
    };
    let Some((expected_gen, spec)) = action else {
        return;
    };
    let ok = match spec {
        Some(spec) => call_register_lan_service(env, activity, &spec),
        None => {
            call_unregister_lan_service(env, activity);
            true
        }
    };
    if ok {
        let mut desired = DESIRED_LAN_SERVICE
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if desired.generation == expected_gen {
            desired.delivered = true;
        }
    }
}

fn remember_activity_and_replay(env: &mut JNIEnv<'_>, activity: &JObject<'_>) {
    let mut activity_changed = false;
    match (env.get_java_vm(), env.new_global_ref(activity)) {
        (Ok(vm), Ok(global_activity)) => {
            let mut slot = ACTIVITY.lock().unwrap_or_else(|p| p.into_inner());
            activity_changed = match slot.as_ref() {
                Some((_, prev)) => !env.is_same_object(prev.as_obj(), activity).unwrap_or(false),
                None => true,
            };
            *slot = Some((Arc::new(vm), global_activity));
        }
        _ => {
            clear_jni_exception(env, "remember_activity");
        }
    }
    apply_desired_lan_service_on_ui_thread(env, activity, activity_changed);
}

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
pub fn set_subtitle_menu(
    window: tauri::WebviewWindow,
    items: Vec<crate::subtitle_menu::Item>,
) -> Result<(), String> {
    let json = serde_json::to_string(&items).map_err(|e| e.to_string())?;
    window
        .with_webview(move |webview| {
            webview.jni_handle().exec(move |env, activity, _| {
                let result = env.new_string(json).and_then(|value| {
                    env.call_method(
                        activity,
                        "setSubtitleMenu",
                        "(Ljava/lang/String;)V",
                        &[JValue::Object(&value)],
                    )
                });
                if let Err(error) = result {
                    log::error!("setSubtitleMenu: {error}");
                    clear_jni_exception(env, "setSubtitleMenu");
                }
            });
        })
        .map_err(|e| e.to_string())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeSubtitleMenu(
    mut env: JNIEnv<'_>,
    _activity: JObject<'_>,
    action: jni::objects::JString<'_>,
) {
    if let Some(app) = APP.get()
        && let Ok(action) = env.get_string(&action)
    {
        crate::subtitle_menu::dispatch(app, &action.to_string_lossy());
    }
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

/// Opens a game's screenshot folder in Hitode's `DriveProvider` root.
pub(crate) async fn reveal_screenshots(app: &AppHandle, game_id: &str) -> Result<(), String> {
    reveal_directory(app, std::path::Path::new(game_id), "revealScreenshots").await
}

/// Opens a folder under drive C: in Hitode's `DriveProvider` root.
pub(crate) async fn reveal_drive_folder(
    app: &AppHandle,
    relative: &std::path::Path,
) -> Result<(), String> {
    reveal_directory(app, relative, "revealDriveFolder").await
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

/// Whether the device has an S Pen, whose Bluetooth kind can send air
/// actions: Settings and the pause menu offer them only there.
pub(crate) fn has_spen() -> bool {
    let activity = ACTIVITY.lock().unwrap();
    let Some((vm, activity)) = activity.as_ref() else {
        return false;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return false;
    };
    match env
        .call_method(activity, "hasSpen", "()Z", &[])
        .and_then(|v| v.z())
    {
        Ok(samsung) => samsung,
        Err(error) => {
            log::error!("hasSpen: {error}");
            clear_jni_exception(&mut env, "hasSpen");
            false
        }
    }
}

/// Keystore IPC can block. Snapshot the activity before attaching the worker
/// so the UI thread never waits on it during activity recreation.
pub(crate) fn crypt_credentials(scope: &str, data: &[u8], encrypt: bool) -> Option<Vec<u8>> {
    let (vm, activity) = ACTIVITY.lock().ok()?.clone()?;
    let mut env = vm.attach_current_thread().ok()?;
    let result = env.with_local_frame(8, |env| -> jni::errors::Result<Vec<u8>> {
        let name = env.new_string(scope)?;
        let input = env.byte_array_from_slice(data)?;
        let output = env
            .call_method(
                &activity,
                "cryptCredentials",
                "(Ljava/lang/String;[BZ)[B",
                &[
                    JValue::Object(&name),
                    JValue::Object(&input),
                    JValue::Bool(encrypt.into()),
                ],
            )?
            .l()?;
        env.convert_byte_array(jni::objects::JByteArray::from(output))
    });
    // Device providers can throw. Don't log exceptions containing key details
    // or leave one pending on a reused worker.
    if result.is_err() {
        let _ = env.exception_clear();
    }
    result.ok()
}

/// Adds a note to AnkiDroid, or without one asks for its permission. Returns
/// the outcome that `AnkiDroid.kt` names. Blocks until the player answers.
pub(crate) fn anki(note: Option<&str>) -> Option<String> {
    let (vm, activity) = ACTIVITY.lock().ok()?.clone()?;
    let mut env = vm.attach_current_thread().ok()?;
    let result = env.with_local_frame(4, |env| -> jni::errors::Result<String> {
        let note = match note {
            Some(note) => env.new_string(note)?.into(),
            None => JObject::null(),
        };
        let status = env
            .call_method(
                &activity,
                "anki",
                "(Ljava/lang/String;)Ljava/lang/String;",
                &[JValue::Object(&note)],
            )?
            .l()?;
        Ok(env.get_string(&status.into())?.into())
    });
    if result.is_err() {
        clear_jni_exception(&mut env, "anki");
    }
    result.ok()
}

/// Shows the trackpad cursor at a point of the game surface, in pixels, or
/// hides it. Runs on the UI thread, which the JVM already attached.
pub(crate) fn set_cursor(point: Option<(f32, f32)>, style: adv_shell::mobile::CursorStyle) {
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
        "(ZFFZ)V",
        &[
            JValue::Bool(point.is_some().into()),
            JValue::Float(x),
            JValue::Float(y),
            JValue::Bool((style == adv_shell::mobile::CursorStyle::Context).into()),
        ],
    ) {
        log::error!("setCursor: {error}");
        clear_jni_exception(&mut env, "setCursor");
    }
}

/// Registers the `_hitode-sync._tcp` NSD service on MainActivity (foreground only).
pub(crate) fn register_lan_service(
    port: u16,
    device_id: &str,
    fingerprint: &str,
    device_name: &str,
    platform: &str,
) {
    let spec = LanServiceSpec {
        port,
        device_id: device_id.to_owned(),
        fingerprint: fingerprint.to_owned(),
        device_name: device_name.to_owned(),
        platform: platform.to_owned(),
    };
    {
        let mut desired = DESIRED_LAN_SERVICE
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        desired.generation = desired.generation.wrapping_add(1);
        desired.spec = Some(spec);
        desired.delivered = false;
    }
    let _ = dispatch_on_ui_thread("registerLanSyncService", |env, activity| {
        apply_desired_lan_service_on_ui_thread(env, activity, false);
    });
}

/// Unregisters the `_hitode-sync._tcp` NSD service on MainActivity.
pub(crate) fn unregister_lan_service() {
    {
        let mut desired = DESIRED_LAN_SERVICE
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        desired.generation = desired.generation.wrapping_add(1);
        desired.spec = None;
        desired.delivered = false;
    }
    let _ = dispatch_on_ui_thread("unregisterLanSyncService", |env, activity| {
        apply_desired_lan_service_on_ui_thread(env, activity, false);
    });
}

/// Discovers nearby `_hitode-sync._tcp` services via Android's `NsdManager`.
/// Dispatches non-blocking discovery start on the Activity UI thread via Wry's
/// JNI pipe and awaits the asynchronous JNI callback, so no Tokio blocking
/// thread ever attaches/detaches ART or calls `NsdManager` off-Looper.
pub(crate) fn discover_lan_peers_json(timeout_ms: u32) -> String {
    let clamped_ms = timeout_ms.clamp(200, 4000);
    let scan_id = NEXT_LAN_SCAN_ID.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = sync_channel(1);
    PENDING_LAN_SCANS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(scan_id, tx);
    let _guard = PendingLanScanGuard(scan_id);

    let scheduled = dispatch_on_ui_thread("startLanSyncDiscovery", move |env, activity| {
        let started = match env
            .call_method(
                activity,
                "startLanSyncDiscovery",
                "(JI)Z",
                &[JValue::Long(scan_id), JValue::Int(clamped_ms as i32)],
            )
            .and_then(|v| v.z())
        {
            Ok(ok) => ok,
            Err(error) => {
                log::error!("startLanSyncDiscovery: {error}");
                clear_jni_exception(env, "startLanSyncDiscovery");
                false
            }
        };
        if !started {
            finish_lan_scan(scan_id, "[]".into());
        }
    });
    if !scheduled {
        return "[]".into();
    }

    rx.recv_timeout(Duration::from_millis(u64::from(clamped_ms) + 1000))
        .unwrap_or_else(|_| "[]".into())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativePairingLink(
    mut env: JNIEnv<'_>,
    _activity: JObject<'_>,
    uri: jni::objects::JString<'_>,
) {
    match env.get_string(&uri) {
        Ok(value) => crate::sync_lan::receive_pairing_link(APP.get(), &String::from(value)),
        Err(_) => clear_jni_exception(&mut env, "nativePairingLink"),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeSystemDeviceName(
    mut env: JNIEnv<'_>,
    _activity: JObject<'_>,
    name: jni::objects::JString<'_>,
) {
    if name.is_null() {
        return;
    }
    match env.get_string(&name) {
        Ok(s) => {
            let text: String = s.into();
            crate::save_sync::set_system_device_name(&text);
        }
        Err(error) => {
            log::error!("nativeSystemDeviceName: get_string: {error}");
            clear_jni_exception(&mut env, "nativeSystemDeviceName");
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeLanDiscoveryComplete(
    mut env: JNIEnv<'_>,
    _activity: JObject<'_>,
    scan_id: jlong,
    json: jni::objects::JString<'_>,
) {
    let payload = if json.is_null() {
        "[]".to_owned()
    } else {
        match env.get_string(&json) {
            Ok(s) => s.into(),
            Err(error) => {
                log::error!("nativeLanDiscoveryComplete: get_string: {error}");
                clear_jni_exception(&mut env, "nativeLanDiscoveryComplete");
                "[]".to_owned()
            }
        }
    };
    finish_lan_scan(scan_id, payload);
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
    remember_activity_and_replay(&mut env, &activity);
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
    radius: jfloat,
) {
    crate::game::touch(pointer, action, x, y, radius);
}

/// A stylus event (AND-APP-14): MotionEvent's down (0), up (1), move (2)
/// and cancel (3), or hover (7), hover exit (10) and a button change (11).
/// `buttons` holds the primary (1) and secondary (2) barrel buttons.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativePen(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
    action: jint,
    x: jfloat,
    y: jfloat,
    eraser: jboolean,
    buttons: jint,
) {
    crate::game::pen(action, x, y, eraser != 0, buttons);
}

/// A mouse or trackpad pointer over the game (AND-APP-14): where it is, and
/// the left (1), right (2) and middle (4) buttons it holds.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeMouse(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
    x: jfloat,
    y: jfloat,
    buttons: jint,
) {
    crate::game::mouse(x, y, buttons);
}

/// A mouse wheel over the game, in notches away from the user.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeWheel(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
    notches: jfloat,
) {
    crate::game::wheel(notches);
}

/// A hardware key (AND-APP-20). Returns whether the game took it; the
/// webview or the system gets the others.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeKey(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
    code: jint,
    down: jboolean,
    repeat: jboolean,
) -> jboolean {
    let claimed = APP
        .get()
        .is_none_or(|app| app.state::<OverlayState>().router().keyboard() == Target::Overlay);
    crate::game::key(code, down != 0, repeat != 0, claimed).into()
}

/// A Bluetooth S Pen air action (AND-APP-14), in the order of
/// `res/xml/spen_remote_actions.xml`: click, double click, swipe up, down,
/// left and right, then a clockwise and a counterclockwise circle.
#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeSpenAction(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
    action: jint,
) {
    const KINDS: [&str; 8] = [
        "air-click",
        "air-double",
        "air-up",
        "air-down",
        "air-left",
        "air-right",
        "air-cw",
        "air-ccw",
    ];
    let (Some(app), Some(kind)) = (
        APP.get(),
        usize::try_from(action).ok().and_then(|i| KINDS.get(i)),
    ) else {
        return;
    };
    // A click lets go of a locked skip and goes no further, as a touch does.
    if *kind == "air-click" && crate::ctrl_lock::take() {
        crate::game::lock_ctrl(false);
        crate::ctrl_lock::unlocked(app);
        return;
    }
    crate::mobile_view::pen_shortcut(app, kind);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeFocusLost(
    _env: JNIEnv<'_>,
    _activity: JObject<'_>,
) {
    crate::game::focus_lost();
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
    mut env: JNIEnv<'_>,
    activity: JObject<'_>,
) {
    remember_activity_and_replay(&mut env, &activity);
    forward_resume();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_launcher_MainActivity_nativeDestroy(
    env: JNIEnv<'_>,
    activity: JObject<'_>,
) {
    let mut slot = ACTIVITY.lock().unwrap_or_else(|p| p.into_inner());
    let same = slot.as_ref().is_some_and(|(_, prev)| {
        env.is_same_object(prev.as_obj(), &activity)
            .unwrap_or(false)
    });
    if same {
        *slot = None;
        fail_all_lan_scans();
    }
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

fn forward_pause() {
    crate::game::lifecycle(false);
    if let Some(app) = APP.get() {
        crate::sync_lan::on_background(app);
    }
}

fn forward_resume() {
    crate::game::lifecycle(true);
    if let Some(app) = APP.get() {
        crate::sync_lan::on_foreground(app);
    }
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

/// The lowest charge among tracked controllers that are discharging
/// (`MainActivity.gamepadLowestBattery`, API 31+).
pub async fn gamepad_lowest_battery(app: &AppHandle) -> Option<u8> {
    let (reply, result) = std::sync::mpsc::sync_channel(1);
    app.get_webview_window("main")?
        .with_webview(move |webview| {
            webview.jni_handle().exec(move |env, activity, _| {
                let percent = env
                    .call_method(activity, "gamepadLowestBattery", "()I", &[])
                    .and_then(|value| value.i())
                    .unwrap_or_else(|error| {
                        log::error!("gamepadLowestBattery: {error}");
                        -1
                    });
                let _ = reply.send(u8::try_from(percent).ok());
            });
        })
        .ok()?;
    tauri::async_runtime::spawn_blocking(move || result.recv().ok().flatten())
        .await
        .ok()
        .flatten()
}

/// Plays a short rumble on a tracked controller (`MainActivity.gamepadRumble`).
pub fn gamepad_rumble(app: &AppHandle, device_id: &str, strong: bool) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let device_id = device_id.to_string();
    let _ = window.with_webview(move |webview| {
        webview.jni_handle().exec(move |env, activity, _| {
            let Ok(id) = env.new_string(&device_id) else {
                return;
            };
            if let Err(error) = env.call_method(
                activity,
                "gamepadRumble",
                "(Ljava/lang/String;Z)V",
                &[JValue::Object(&id), JValue::Bool(strong.into())],
            ) {
                log::error!("gamepadRumble: {error}");
            }
        });
    });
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
