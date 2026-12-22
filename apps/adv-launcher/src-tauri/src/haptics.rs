//! A light tick for a discrete step under the finger, such as a pinch moving
//! the library to another column count: the slider segment tick on Android,
//! a selection change on iOS, alignment feedback on a Mac trackpad.

use tauri::AppHandle;

#[tauri::command]
pub fn haptic_tick(app: AppHandle) {
    tick(&app);
}

#[cfg(all(desktop, not(target_os = "macos")))]
pub(crate) fn tick(_: &AppHandle) {}

#[cfg(target_os = "android")]
pub(crate) fn tick(app: &AppHandle) {
    use jni::objects::JValue;
    use std::sync::atomic::{AtomicI32, Ordering};
    use tauri::Manager;
    /// `HapticFeedbackConstants.SEGMENT_TICK` (API 34+); falls back to
    /// `HapticFeedbackConstants.CLOCK_TICK` (API 21+) on API 29-33.
    const SEGMENT_TICK: i32 = 26;
    const CLOCK_TICK: i32 = 4;
    static API_LEVEL: AtomicI32 = AtomicI32::new(0);
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let _ = window.with_webview(|webview| {
        webview.jni_handle().exec(|env, _, view| {
            let mut api = API_LEVEL.load(Ordering::Relaxed);
            if api == 0 {
                api = env
                    .find_class("android/os/Build$VERSION")
                    .and_then(|cls| env.get_static_field(cls, "SDK_INT", "I"))
                    .and_then(|val| val.i())
                    .unwrap_or(-1);
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
                API_LEVEL.store(api, Ordering::Relaxed);
            }
            let tick = [JValue::Int(if api >= 34 {
                SEGMENT_TICK
            } else {
                CLOCK_TICK
            })];
            if let Err(error) = env.call_method(view, "performHapticFeedback", "(I)Z", &tick) {
                log::error!("performHapticFeedback: {error}");
            }
        });
    });
}

#[cfg(target_os = "ios")]
pub(crate) fn tick(app: &AppHandle) {
    use objc2::MainThreadMarker;
    use objc2::rc::Retained;
    use objc2_ui_kit::UISelectionFeedbackGenerator;
    thread_local! {
        static GENERATOR: Retained<UISelectionFeedbackGenerator> =
            UISelectionFeedbackGenerator::new(MainThreadMarker::new().unwrap());
    }
    let _ = app.run_on_main_thread(|| {
        GENERATOR.with(|generator| {
            generator.selectionChanged();
            // Keeps the Taptic Engine awake for the next step of the gesture.
            generator.prepare();
        });
    });
}

#[cfg(target_os = "macos")]
pub(crate) fn tick(_: &AppHandle) {
    use objc2_app_kit::{
        NSHapticFeedbackManager, NSHapticFeedbackPattern, NSHapticFeedbackPerformanceTime,
        NSHapticFeedbackPerformer,
    };
    NSHapticFeedbackManager::defaultPerformer().performFeedbackPattern_performanceTime(
        NSHapticFeedbackPattern::Alignment,
        NSHapticFeedbackPerformanceTime::Now,
    );
}
