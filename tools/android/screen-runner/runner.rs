//! adv-run on an Android screen. `RunnerActivity` owns the window and calls
//! this from its UI thread, which also runs the session's main loop.
#![cfg(target_os = "android")]
use adv_shell::{
    Execution, Options, Session,
    mobile::{Layout, Rect},
    window::{GameView, TouchAction},
};
use jni::{
    JNIEnv,
    objects::{JClass, JObject, JObjectArray, JString},
    sys::{jboolean, jfloat, jfloatArray, jint, jstring},
};
use ndk_sys::ANativeWindow;
use std::{cell::RefCell, path::Path, path::PathBuf, ptr::NonNull, rc::Rc};

thread_local! {
    static GAME: RefCell<Option<Game>> = const { RefCell::new(None) };
    static ENDED: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Fields drop in order: the session ends before its view and execution.
struct Game {
    session: Session,
    view: Rc<GameView>,
    _execution: Execution,
}

fn with_game<R>(f: impl FnOnce(&Game) -> R) -> Option<R> {
    GAME.with_borrow(|game| game.as_ref().map(f))
}

/// Borrows a Java Surface's window for `f`; both the view and the session
/// keep references of their own.
fn with_window<R>(
    env: &JNIEnv<'_>,
    surface: &JObject<'_>,
    f: impl FnOnce(Option<NonNull<ANativeWindow>>) -> R,
) -> R {
    let window = if surface.is_null() {
        None
    } else {
        // SAFETY: JNI supplies a live environment and Surface for this call.
        NonNull::new(unsafe {
            ndk_sys::ANativeWindow_fromSurface(
                env.get_native_interface().cast(),
                surface.as_raw().cast(),
            )
        })
    };
    let result = f(window);
    if let Some(window) = window {
        // SAFETY: balances the reference `fromSurface` acquired.
        unsafe { ndk_sys::ANativeWindow_release(window.as_ptr()) };
    }
    result
}

struct Start {
    arguments: Vec<String>,
    files: PathBuf,
    size: (u32, u32),
    density: f64,
}

fn arguments(env: &mut JNIEnv<'_>, array: &JObjectArray<'_>) -> jni::errors::Result<Vec<String>> {
    (0..env.get_array_length(array)?)
        .map(|n| {
            let word = JString::from(env.get_object_array_element(array, n)?);
            Ok(env.get_string(&word)?.into())
        })
        .collect()
}

fn options(start: &Start) -> Result<(Options, PathBuf), String> {
    let folder = |name: &str| start.files.join(name).to_string_lossy().into_owned();
    let mut words = start.arguments.clone();
    // Saves and the prefix outlive a run, as in the launcher.
    words.extend(["--data-dir".into(), folder("overlay")]);
    words.extend(["--wine-prefix".into(), folder("prefix")]);
    let mut options = Options::parse_args(words.into_iter())?.ok_or("no game to run")?;
    options.gpu_health_dir = Some(start.files.join("gpu"));
    let wine = options.wine.clone().ok_or("--wine DIST is required")?;
    Ok((options, wine))
}

fn run(start: &Start, window: Option<NonNull<ANativeWindow>>) -> Result<Game, String> {
    let window = window.ok_or("the activity has no window")?;
    let (options, wine) = options(start)?;
    if !Path::new(&wine).is_dir() {
        return Err("the Wine distribution is not readable by apps".into());
    }
    let (width, height) = start.size;
    let view = GameView::new(width, height)?;
    let points = [width, height].map(|v| f64::from(v) / start.density);
    view.set_screen(
        Layout {
            width: points[0],
            height: points[1],
            game: Rect {
                x: 0.0,
                y: 0.0,
                width: points[0],
                height: points[1],
            },
            ..Layout::default()
        },
        start.density,
    );
    // Guest dialogs have no overlay here, so they are at least visible in the log.
    view.set_listener(Box::new(|event| {
        if let adv_shell::window::ViewEvent::Dialogs(dialogs) = event {
            log::warn!("guest dialogs need the launcher or --auto-dialog-ms: {dialogs:?}");
        }
    }));
    // SAFETY: the caller's window is live, and the view acquires a reference.
    unsafe { view.set_window(Some(window), width, height) };
    let exit_file = start.files.join("runner-exit");
    let execution = Execution::new(wine)?;
    // SAFETY: as above; the session acquires a reference.
    let session = unsafe {
        Session::new_with_execution_surface(
            view.clone(),
            window,
            start.size,
            options,
            Box::new(move |result| {
                let ended = match result {
                    Ok(finished) => {
                        let code = finished.exit_code;
                        if let Err(error) =
                            std::fs::write(&exit_file, format!("{} {code}", std::process::id()))
                        {
                            log::warn!("recording runner exit: {error}");
                        }
                        format!("exit code {code}")
                    }
                    Err(error) => error.message,
                };
                ENDED.set(Some(ended));
            }),
            &execution,
        )
    }?;
    Ok(Game {
        session,
        view,
        _execution: execution,
    })
}

fn text(env: &JNIEnv<'_>, text: Option<String>) -> jstring {
    text.and_then(|text| env.new_string(text).ok())
        .map_or(std::ptr::null_mut(), |text| text.into_raw())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_runner_RunnerActivity_nativeStart(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    application: JObject<'_>,
    words: JObjectArray<'_>,
    files: JString<'_>,
    surface: JObject<'_>,
    width: jint,
    height: jint,
    density: jfloat,
) -> jstring {
    adv_shell::init_system_log();
    let mut start = || {
        let start = Start {
            arguments: arguments(&mut env, &words).map_err(|e| e.to_string())?,
            files: PathBuf::from(String::from(
                env.get_string(&files).map_err(|e| e.to_string())?,
            )),
            size: (width as u32, height as u32),
            density: f64::from(density),
        };
        let vm = env.get_java_vm().map_err(|e| e.to_string())?;
        static APPLICATION: std::sync::OnceLock<jni::objects::GlobalRef> =
            std::sync::OnceLock::new();
        let context = env
            .new_global_ref(&application)
            .map_err(|e| e.to_string())?;
        APPLICATION.get_or_init(|| {
            // SAFETY: the VM and application reference live for the process.
            unsafe {
                ndk_context::initialize_android_context(
                    vm.get_java_vm_pointer().cast(),
                    context.as_obj().as_raw().cast(),
                );
            }
            context
        });
        with_window(&env, &surface, |window| run(&start, window))
    };
    match start() {
        Ok(game) => {
            GAME.set(Some(game));
            std::ptr::null_mut()
        }
        Err(error) => text(&env, Some(error)),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_runner_RunnerActivity_nativeSurface(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    surface: JObject<'_>,
    width: jint,
    height: jint,
) {
    with_window(&env, &surface, |window| {
        // SAFETY: the view acquires a reference to the live window.
        with_game(|game| unsafe { game.view.set_window(window, width as u32, height as u32) });
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_runner_RunnerActivity_nativeTouch(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    pointer: jint,
    action: jint,
    x: jfloat,
    y: jfloat,
    radius: jfloat,
) {
    let action = match action {
        0 => TouchAction::Down,
        1 => TouchAction::Up,
        2 => TouchAction::Move,
        3 => TouchAction::Cancel,
        _ => return,
    };
    with_game(|game| game.view.touch(pointer, action, x, y, radius));
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_runner_RunnerActivity_nativeKey(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    code: jint,
    down: jboolean,
) {
    with_game(|game| {
        game.view.key(code, down != 0, false, false);
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_runner_RunnerActivity_nativeActive(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    active: jboolean,
) {
    with_game(|game| {
        game.session.set_active(active != 0);
        game.session.set_paused(active == 0);
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_runner_RunnerActivity_nativeFrames(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jfloatArray {
    let frames = with_game(|game| game.session.frame_intervals()).unwrap_or_default();
    env.new_float_array(frames.len() as i32)
        .and_then(|array| {
            env.set_float_array_region(&array, 0, &frames)?;
            Ok(array.into_raw())
        })
        .unwrap_or(std::ptr::null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_hitode_runner_RunnerActivity_nativeEnded(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let ended = ENDED.take();
    if ended.is_some() {
        drop(GAME.take());
    }
    text(&env, ended)
}
