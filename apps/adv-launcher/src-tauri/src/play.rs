//! Game-run types and bookkeeping shared by the macOS and Android hosts.
use crate::library::{self, LastRun, Library, PlaytimeSegment};
use adv_shell::Session;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tauri::{Emitter, Manager, WebviewWindow};

#[derive(Clone, Serialize)]
#[serde(untagged)]
enum Finished {
    Exit {
        #[serde(rename = "gameId")]
        game_id: String,
        #[serde(rename = "exitCode")]
        exit_code: u8,
        /// Failure and frame timing for the anonymous report.
        summary: adv_report::RunSummary,
        /// What a script wrote to the registry.
        #[serde(skip_serializing_if = "Option::is_none")]
        registry: Option<crate::drive::RegistryImport>,
        /// Font families the game asked for that nothing installed provides;
        /// kept on this device, never in a report.
        #[serde(rename = "missingFonts")]
        missing_fonts: Vec<String>,
    },
    Error {
        #[serde(rename = "gameId")]
        game_id: String,
        error: String,
        /// The failure kind and time bucket; never the error text.
        summary: adv_report::RunSummary,
    },
}

/// A running script: its console's input and its playtime tracker, which only
/// begins counting once the script shows a frame or a dialog (WINE-SES-11).
pub(crate) struct Script {
    input: adv_shell::ConsoleInput,
    playtime: Option<PlaytimeSession>,
}
static SCRIPT: Mutex<Option<Script>> = Mutex::new(None);
static SESSION_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct DoneGuard(Option<Box<dyn FnOnce() + Send>>);
impl Drop for DoneGuard {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

struct InFlightGuard(PlaytimeSession);
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.inner.state.lock().unwrap().end_checkpoint();
    }
}

/// Pure active-playtime accumulator keeping subsecond remainders and
/// wall-stamped pending segments across incremental checkpoints while
/// excluding paused and sleeping intervals.
struct PlaytimeState {
    counting: bool,
    paused: bool,
    finished: bool,
    running_since: Option<Instant>,
    remainder: Duration,
    pending: Vec<PlaytimeSegment>,
    in_flight: usize,
}

impl PlaytimeState {
    fn new(is_script: bool, now: Instant) -> Self {
        Self {
            counting: !is_script,
            paused: false,
            finished: false,
            running_since: (!is_script).then_some(now),
            remainder: Duration::ZERO,
            pending: Vec::new(),
            in_flight: 0,
        }
    }

    fn on_shown(&mut self, now: Instant) {
        if self.finished || self.counting {
            return;
        }
        self.counting = true;
        if !self.paused {
            self.running_since = Some(now);
        }
    }

    fn set_paused(&mut self, paused: bool, now: Instant, wall_now: u64) {
        if self.finished || self.paused == paused {
            return;
        }
        if paused {
            self.accrue(now, wall_now);
            self.paused = true;
            self.running_since = None;
        } else {
            self.paused = false;
            if self.counting {
                self.running_since = Some(now);
            }
        }
    }

    fn accrue(&mut self, now: Instant, wall_now: u64) {
        if !self.finished
            && self.counting
            && !self.paused
            && let Some(since) = self.running_since
        {
            self.remainder += now.saturating_duration_since(since);
            self.running_since = Some(now);
            let secs = self.remainder.as_secs().min(u32::MAX as u64) as u32;
            if secs > 0 {
                self.remainder = self
                    .remainder
                    .saturating_sub(Duration::from_secs(u64::from(secs)));
                self.pending.push(PlaytimeSegment {
                    ended: wall_now,
                    seconds: secs,
                });
            }
        }
    }

    fn has_pending_flush(&self, now: Instant) -> bool {
        if self.finished || !self.counting {
            return false;
        }
        let extra = self
            .running_since
            .map_or(Duration::ZERO, |since| now.saturating_duration_since(since));
        !self.pending.is_empty() || (self.remainder + extra).as_secs() > 0
    }

    fn begin_checkpoint(&mut self, now: Instant) -> bool {
        if !self.has_pending_flush(now) && self.in_flight == 0 {
            return false;
        }
        self.in_flight += 1;
        true
    }

    fn end_checkpoint(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(1);
    }

    fn take_pending(&mut self, now: Instant, wall_now: u64) -> Vec<PlaytimeSegment> {
        if self.finished || !self.counting {
            return Vec::new();
        }
        self.accrue(now, wall_now);
        std::mem::take(&mut self.pending)
    }

    fn restore_pending(&mut self, mut segments: Vec<PlaytimeSegment>) {
        if !segments.is_empty() {
            segments.append(&mut self.pending);
            self.pending = segments;
        }
    }

    fn finish(&mut self, now: Instant, wall_now: u64) -> Option<Vec<PlaytimeSegment>> {
        if self.finished {
            return None;
        }
        self.accrue(now, wall_now);
        self.running_since = None;
        self.finished = true;
        if !self.counting {
            return None;
        }
        self.remainder = Duration::ZERO;
        Some(std::mem::take(&mut self.pending))
    }
}

struct PlaytimeInner {
    game_id: String,
    session_gen: u64,
    state: Mutex<PlaytimeState>,
}

/// Shared incremental playtime tracker for one running game session.
#[derive(Clone)]
pub(crate) struct PlaytimeSession {
    inner: Arc<PlaytimeInner>,
}

impl PlaytimeSession {
    pub(crate) fn new(game_id: String, session_gen: u64, is_script: bool) -> Self {
        Self {
            inner: Arc::new(PlaytimeInner {
                game_id,
                session_gen,
                state: Mutex::new(PlaytimeState::new(is_script, Instant::now())),
            }),
        }
    }

    pub(crate) fn set_paused(&self, paused: bool) {
        self.inner
            .state
            .lock()
            .unwrap()
            .set_paused(paused, Instant::now(), library::now());
    }

    pub(crate) fn on_shown(&self) {
        self.inner.state.lock().unwrap().on_shown(Instant::now());
    }

    /// Flushes any accrued whole-second segments into `library` without holding
    /// the tracker lock across disk I/O. Restores the segments if saving fails.
    pub(crate) fn flush_into_library(
        &self,
        library: &mut Library,
        now: Instant,
        wall_now: u64,
    ) -> io::Result<()> {
        let segments = self.inner.state.lock().unwrap().take_pending(now, wall_now);
        if segments.is_empty() {
            return Ok(());
        }
        if let Err(error) =
            library.checkpoint_play_time(&self.inner.game_id, self.inner.session_gen, &segments)
        {
            self.inner.state.lock().unwrap().restore_pending(segments);
            return Err(error);
        }
        Ok(())
    }

    /// Persists an immediate playtime checkpoint off the UI thread, invoking
    /// `on_done` once persistence completes (including any earlier in-flight
    /// checkpoint).
    pub(crate) fn checkpoint(
        &self,
        app: tauri::AppHandle,
        on_done: Option<Box<dyn FnOnce() + Send>>,
    ) {
        let guard = DoneGuard(on_done);
        if !self
            .inner
            .state
            .lock()
            .unwrap()
            .begin_checkpoint(Instant::now())
        {
            return;
        }
        let tracker = self.clone();
        let in_flight = InFlightGuard(tracker.clone());
        tauri::async_runtime::spawn_blocking(move || {
            let _guard = guard;
            let _in_flight = in_flight;
            let state = app.state::<Mutex<Library>>();
            let mut lib = state.lock().unwrap();
            if let Err(error) = tracker.flush_into_library(&mut lib, Instant::now(), library::now())
            {
                log::warn!("could not checkpoint play time: {error}");
            }
            drop(lib);
        });
    }

    /// Stops tracking and seals the session in `library` when the run counts
    /// toward play history.
    pub(crate) fn finish_into_library(
        &self,
        library: &mut Library,
        now: Instant,
        active_ended: u64,
        run: LastRun,
    ) -> Option<io::Result<()>> {
        let remaining = self.inner.state.lock().unwrap().finish(now, active_ended);
        remaining.map(|segments| {
            library.finished_session(&self.inner.game_id, self.inner.session_gen, &segments, run)
        })
    }
}

/// Allocates a monotonically increasing generation identifier for a session so
/// late pause/background checkpoints can never overwrite a completed session.
pub(crate) fn next_session_gen() -> u64 {
    SESSION_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

/// Persists a live save-tracking checkpoint off both the UI thread and the
/// execution thread when pausing or backgrounding so a crash or mobile OOM
/// kill cannot lose newly discovered save paths (HOST-SAVE-6).
pub(crate) fn checkpoint_saves(
    app: tauri::AppHandle,
    game_id: String,
    set_id: Option<String>,
    rx: std::sync::mpsc::Receiver<Option<adv_shell::PendingSaves>>,
    mode: crate::saves::MergeMode,
    session_gen: u64,
) {
    checkpoint_saves_with_done(app, game_id, set_id, rx, mode, session_gen, None);
}

/// Same as [`checkpoint_saves`], invoking `on_done` once settlement and disk
/// persistence complete (used on iOS to end a `UIBackgroundTaskIdentifier`).
pub(crate) fn checkpoint_saves_with_done(
    app: tauri::AppHandle,
    game_id: String,
    set_id: Option<String>,
    rx: std::sync::mpsc::Receiver<Option<adv_shell::PendingSaves>>,
    mode: crate::saves::MergeMode,
    session_gen: u64,
    on_done: Option<Box<dyn FnOnce() + Send>>,
) {
    let guard = DoneGuard(on_done);
    if mode == crate::saves::MergeMode::Disabled {
        return;
    }
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        if let Ok(Some(pending)) = rx.recv_timeout(std::time::Duration::from_millis(800)) {
            let observation = pending.settle_offline();
            if !observation.is_empty() {
                crate::saves::record_observation(
                    &app,
                    &game_id,
                    set_id.as_deref(),
                    observation,
                    mode,
                    true,
                    session_gen,
                );
            }
        }
    });
}

/// The session of `script`, when prepared for one, has started.
pub(crate) fn started(script: Option<Script>, playtime: &PlaytimeSession) {
    if let Some(mut script) = script {
        script.playtime = Some(playtime.clone());
        *SCRIPT.lock().unwrap() = Some(script);
    }
}

/// Sends a line to the running script, as Enter does.
#[tauri::command]
pub fn script_input(line: String) -> Result<(), String> {
    let mut script = SCRIPT.lock().unwrap();
    let script = script.as_mut().ok_or("no script is running")?;
    script.input.line(&line).map_err(|e| e.to_string())
}

/// The running script first showed something: the game view takes over.
pub(crate) fn shown(window: &WebviewWindow, id: &str) {
    if let Some(playtime) = SCRIPT
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|script| script.playtime.clone())
    {
        playtime.on_shown();
    }
    let _ = window.emit("game_shown", id);
}

/// Records the play session in the library and emits `game_finished`. A
/// script counts only from when it showed something, and not at all if it
/// never did. When `exit_code` is `Some(code)`, exits the app after any
/// pending save-profile write or temporary save-set revert finishes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finished(
    window: &WebviewWindow,
    id: String,
    result: Result<adv_shell::Finished, adv_shell::RunError>,
    playtime: PlaytimeSession,
    save_mode: crate::saves::MergeMode,
    save_set_id: Option<String>,
    revert_to_set_id: Option<String>,
    session_gen: u64,
    exit_code: Option<i32>,
    activity_lease: Option<crate::game_storage::Lease>,
) {
    window.state::<crate::translation::Translations>().stop();
    let _ = SCRIPT.lock().unwrap().take();
    crate::saves::mark_session_finished(session_gen);
    // The activity lease still excludes the next launch, even of the same game.
    if crate::distribution::finish_session(&id) {
        tauri::async_runtime::spawn_blocking(crate::distribution::persist_history);
    }
    let result = result.map_err(|mut error| {
        if let Ok(data) = window.app_handle().path().app_data_dir() {
            error.message = crate::redist::win64::settle(&data, &id, error.message);
        }
        error
    });
    let saves = match &result {
        Ok(finished) => finished.saves.clone(),
        Err(error) => error.saves.as_deref().cloned(),
    };
    let summary = match &result {
        Ok(finished) => finished.summary.clone(),
        Err(error) => (*error.summary).clone(),
    };
    let finished_at = Instant::now();
    let library_state = window.state::<Mutex<Library>>();
    let mut library = library_state.lock().unwrap();
    let ended = library::now();
    let active_ended = ended.saturating_sub(finished_at.elapsed().as_millis() as u64);
    let run = LastRun {
        ended,
        summary: Some(summary.clone()),
        error: result.as_ref().err().map(|error| error.message.clone()),
    };
    if let Some(Err(error)) =
        playtime.finish_into_library(&mut library, finished_at, active_ended, run)
    {
        eprintln!("could not save play session: {error}");
    }
    drop(library);
    let save_id = id.clone();
    let payload = match result {
        Ok(finished) => Finished::Exit {
            game_id: id,
            exit_code: finished.exit_code,
            summary,
            registry: finished
                .registry
                .map(|report| crate::drive::RegistryImport {
                    entries: report.entries,
                    normalized_wow64: report.normalized_wow64,
                }),
            missing_fonts: finished.missing_fonts,
        },
        Err(error) => Finished::Error {
            game_id: id,
            summary,
            error: error.message,
        },
    };
    let _ = window.emit("game_finished", payload);
    let network_game = crate::network::ended();
    let needs_post_save = save_mode != crate::saves::MergeMode::Disabled
        || revert_to_set_id.is_some()
        || network_game.is_some();
    if needs_post_save {
        let app = window.app_handle().clone();
        tauri::async_runtime::spawn_blocking(move || {
            let mut lease = activity_lease;
            if let Some(observation) = saves
                && save_mode != crate::saves::MergeMode::Disabled
            {
                crate::saves::record_observation(
                    &app,
                    &save_id,
                    save_set_id.as_deref(),
                    observation,
                    save_mode,
                    false,
                    session_gen,
                );
            }
            if let Some(revert_to) = revert_to_set_id {
                crate::save_sets::revert_temporary_set_after_run(&app, &save_id, &revert_to);
            }
            if let Some(game) = &network_game
                && let Err(error) = crate::network::clear_after_play(&app, game)
            {
                log::warn!("network: {error}");
            }
            // Hold the Activity lease across local save settlement, temporary-set
            // revert, active-head capture, and durable Outbox enqueue so neither a
            // rapid relaunch nor an abrupt app quit can race or drop pending uploads.
            let cloud_queued = if save_mode != crate::saves::MergeMode::Disabled {
                crate::sync_lan::capture_head_after_run(&app, &save_id);
                crate::sync_lan::mark_all_peers_pending_for_game(&app, &save_id);
                crate::sync_cloud::enqueue_after_game_exit(&app, &save_id)
            } else {
                None
            };
            if let Some(copy) = &network_game
                && save_mode != crate::saves::MergeMode::Disabled
            {
                let quitting = exit_code.is_some();
                crate::network::saves::after_play(&app, copy, &save_id, lease.take(), quitting);
            }
            drop(lease.take());
            if save_mode != crate::saves::MergeMode::Disabled {
                if exit_code.is_some() {
                    // Whole-app quit: LAN outbox is already persisted above; give
                    // Cloud a bounded flush (persisting pending on timeout/error).
                    crate::sync_cloud::push_after_game_exit(&app, &save_id, true, cloud_queued);
                } else {
                    // Normal game exit: push LAN in its own thread so sleeping peers never delay
                    // WebDAV/S3 upload or post-exit feedback.
                    let lan_app = app.clone();
                    let lan_id = save_id.clone();
                    std::thread::spawn(move || {
                        crate::sync_lan::push_after_game_exit(&lan_app, &lan_id);
                    });
                    crate::sync_cloud::push_after_game_exit(&app, &save_id, false, cloud_queued);
                }
            }
            if let Some(code) = exit_code {
                let exit_app = app.clone();
                let _ = app.run_on_main_thread(move || exit_app.exit(code));
            }
        });
    } else {
        drop(activity_lease);
        if let Some(code) = exit_code {
            window.app_handle().exit(code);
        }
    }
}

pub(crate) fn upscaler(name: &str) -> Result<adv_shell::Upscaler, String> {
    use adv_shell::Upscaler;
    match name {
        "off" => Ok(Upscaler::Off),
        "anime4k" => Ok(Upscaler::Anime4k),
        "cunny" => Ok(Upscaler::Cunny),
        "artcnn" => Ok(Upscaler::Artcnn),
        "k7" => Ok(Upscaler::K7),
        _ => Err("unknown upscaling filter".into()),
    }
}

/// The Windows a game sees, as the advanced settings store it.
#[derive(Clone, Default, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct System {
    region: Option<adv_report::Region>,
    time_zone: Option<String>,
    windows: Option<adv_report::Windows>,
    date_offset_days: i32,
    variables: Vec<(String, String)>,
    sound_bank: Option<PathBuf>,
}

#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Playback {
    #[serde(default)]
    tuning: adv_report::Tuning,
    #[serde(default)]
    system: System,
    scale: String,
    dedither: bool,
    display_profile: adv_shell::DisplayProfile,
    #[serde(default)]
    custom_aspect: Option<u16>,
    #[serde(default)]
    custom_zoom: Option<u16>,
    volume: u8,
    muted: bool,
    toggle: bool,
    /// Android always pauses in the background (AND-APP-3).
    #[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
    pub(crate) pause_in_background: bool,
    discs: Vec<std::path::PathBuf>,
    font_files: Vec<std::path::PathBuf>,
    font_families: std::collections::BTreeMap<String, String>,
    smoothing: Option<bool>,
    /// Optional one-shot executable (relative to the game folder or absolute)
    /// launched in this game's Wine environment without changing its main exe.
    #[serde(default)]
    exe: Option<String>,
    /// Saved launch arguments by executable path relative to the game folder.
    #[serde(default)]
    launch_arguments: BTreeMap<String, String>,
}

pub(crate) struct GameLaunch {
    pub(crate) exe: PathBuf,
    data_dir: PathBuf,
    codepage: u32,
    installation: (Option<String>, Option<PathBuf>),
    main_arguments: String,
}
impl Playback {
    pub(crate) fn launch(&self, app: &tauri::AppHandle, id: &str) -> Result<GameLaunch, String> {
        let library = app.state::<Mutex<Library>>();
        let library = library.lock().unwrap();
        let (exe, data_dir, codepage) = library.launch(id).map_err(|e| e.to_string())?;
        let installation = library.installation(id).map_err(|e| e.to_string())?;
        let main_arguments = if self.exe.is_none()
            && installation.0.is_none()
            && !self.launch_arguments.is_empty()
        {
            let game = &library.games[library.game(id).map_err(|e| e.to_string())?];
            self.launch_arguments
                .get(&game.exe)
                .cloned()
                .unwrap_or_default()
        } else {
            String::new()
        };
        Ok(GameLaunch {
            exe,
            data_dir,
            codepage,
            installation,
            main_arguments,
        })
    }

    /// Whether this run starts a script rather than the game or a program:
    /// it stays behind the run page until it shows something.
    pub(crate) fn script(&self) -> bool {
        self.exe.as_deref().is_some_and(|exe| {
            std::path::Path::new(exe)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd")
                })
        })
    }

    /// Prepare files off the UI thread before creating the native view.
    pub(crate) async fn prepare(
        &self,
        app: &tauri::AppHandle,
        id: &str,
        launch: GameLaunch,
    ) -> Result<(adv_shell::Options, Option<Script>, crate::saves::MergeMode), String> {
        let GameLaunch {
            exe,
            data_dir,
            codepage,
            installation: (setup, program_files),
            main_arguments,
        } = launch;
        // Another program of the game runs on the game's drives, its folder
        // still the program drive (WINE-SES-12).
        let program = self.exe.as_ref().map(|target| {
            let candidate = std::path::Path::new(target);
            match exe.parent() {
                Some(folder) if candidate.is_relative() => folder.join(candidate),
                _ => candidate.to_path_buf(),
            }
        });
        // Before the check below: this brings back a program that is missing.
        #[cfg(not(windows))]
        let network = {
            let (app, exe, discs) = (app.clone(), exe.clone(), self.discs.clone());
            tauri::async_runtime::spawn_blocking(move || crate::network::attach(&app, &exe, &discs))
                .await
                .map_err(|e| e.to_string())??
        };
        match std::fs::metadata(program.as_deref().unwrap_or(&exe)) {
            _ if setup.is_some() => {}
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err("launch_missing_file".into()),
            Err(error) => {
                return Err(match error.kind() {
                    std::io::ErrorKind::NotFound => "launch_missing_file".into(),
                    std::io::ErrorKind::PermissionDenied => "launch_folder_access".into(),
                    _ => error.to_string(),
                });
            }
        }
        let prediction = (setup.is_none() && network.is_none())
            .then(|| program.as_ref().unwrap_or(&exe).clone());
        let mut options = self.options(exe, data_dir.clone(), codepage)?;
        #[cfg(not(windows))]
        {
            options.network = network;
        }
        options.main_arguments = main_arguments;
        options.program = program.map(|path| adv_shell::Program {
            image: adv_shell::ProgramImage::Host(path),
            arguments: String::new(),
        });
        // A script's console is the run page's (WINE-SES-11).
        let mut script = None;
        if self.script() {
            let window = app.clone();
            let game = id.to_owned();
            let (console, input) = adv_shell::Console::piped(codepage, move |text| {
                let _ = window.emit("script_output", (&game, text));
            })
            .map_err(|e| e.to_string())?;
            options.console = Some(console);
            script = Some(Script {
                input,
                playtime: None,
            });
        }
        let save_mode = if setup.is_some() || self.script() {
            crate::saves::MergeMode::Disabled
        } else if self.exe.is_some() {
            crate::saves::MergeMode::AuxProgram
        } else {
            crate::saves::MergeMode::MainGame
        };
        // A pending install runs its disc's setup with no game yet; both put
        // `C:\Program Files` in the folder the player chose.
        if let Some(setup) = setup {
            options.run_alone(adv_shell::Program {
                image: adv_shell::ProgramImage::Guest(setup),
                arguments: String::new(),
            });
        }
        options.install_dir = program_files;
        crate::drive::apply(app, &data_dir, &mut options)?;
        let on_win64 = options.wine.is_some();
        if let Ok(cache_root) = app.path().app_cache_dir() {
            // tools/dev.py opts in just this launcher process via adb run-as.
            #[cfg(all(target_os = "android", debug_assertions))]
            {
                options.debug |= std::fs::read_to_string(cache_root.join("hitode-debug"))
                    .is_ok_and(|pid| pid.trim() == std::process::id().to_string());
            }
            let gpu_root = cache_root.join("gpu");
            options.gpu_health_dir = Some(gpu_root.clone());
            if let Some(game_id) = data_dir.file_name() {
                options.d3d9_shader_cache = Some(gpu_root.join(game_id));
            }
        }
        let app_data = app.path().app_data_dir().map_err(|e| e.to_string())?;
        let game = id.to_owned();
        tauri::async_runtime::spawn_blocking(move || {
            crate::drive::prepare_wine(&app_data, on_win64, Some(&game), prediction.as_deref())
        })
        .await
        .map_err(|e| e.to_string())??;
        Ok((options, script, save_mode))
    }

    pub(crate) fn apply(&self, session: &Session) -> Result<(), String> {
        let scale = match self.scale.as_str() {
            "fit" => adv_shell::Scaling::Fit,
            "int" => adv_shell::Scaling::Integer,
            "stretch" => adv_shell::Scaling::Stretch,
            "custom" => adv_shell::Scaling::Custom {
                aspect: self.custom_aspect.unwrap_or(1778).clamp(500, 3000),
                zoom: self.custom_zoom.unwrap_or(1000).clamp(500, 1000),
            },
            _ => return Err("unknown scaling mode".into()),
        };
        session.set_view_settings(adv_shell::ViewSettings {
            scaling: scale,
            dedither: self.dedither,
            profile: self.display_profile,
        });
        session.set_volume(if self.muted { 0 } else { self.volume });
        session.set_fast_forward_toggle(self.toggle);
        Ok(())
    }

    /// Game options from the library entry and these playback settings.
    pub(crate) fn options(
        &self,
        exe: std::path::PathBuf,
        data_dir: std::path::PathBuf,
        codepage: u32,
    ) -> Result<adv_shell::Options, String> {
        let mut options = adv_shell::Options::new(exe, data_dir);
        options.codepage = Some(codepage);
        options.apply_playback(self.tuning)?;
        let system = self.system.clone();
        options.apply_system(adv_shell::System {
            region: system.region,
            time_zone: system.time_zone,
            windows: system.windows,
            date_offset_days: system.date_offset_days,
            variables: system.variables,
            sound_bank: system.sound_bank,
        })?;
        // Mount up to four discs simultaneously on D:–G:; any additional discs
        // remain swappable into D: at runtime (WINE-SES-13).
        options.cdroms = self
            .discs
            .iter()
            .take(4)
            .enumerate()
            .map(|(i, p)| ((b'D' + i as u8) as char, p.clone()))
            .collect();
        options.font_files = self.font_files.clone();
        options.font_families = self.font_families.clone();
        options.font_smoothing = self.smoothing;
        Ok(options)
    }
}

/// Original readings stay in this game window. The presentation boundary
/// carries no guest addresses, buffers, or references to the running game.
pub(crate) fn subtitle_sink(window: WebviewWindow, subscription: u32) -> adv_shell::SubtitleSink {
    #[derive(Clone, Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Reading {
        source: String,
        signature: String,
        hook: bool,
        manual: bool,
        text: String,
        settle_ms: u64,
    }
    #[derive(Clone, Serialize)]
    struct Batch {
        readings: Vec<Reading>,
        skipping: bool,
    }
    let event = format!("game-subtitle-{subscription}");
    Box::new(move |lines, skipping| {
        let readings: Vec<_> = lines
            .into_iter()
            .map(|line| Reading {
                signature: format!("{:016x}", line.signature),
                source: if line.source == 0 {
                    String::new()
                } else {
                    format!(
                        "{} {}",
                        line.engine.as_deref().unwrap_or("GDI"),
                        line.source
                    )
                },
                hook: line.engine.is_some(),
                manual: line.engine.as_deref() == Some("H-Code"),
                text: line.text,
                settle_ms: line.settle_delay.as_millis() as u64,
            })
            .collect();
        let _ = window.emit_to(window.label(), &event, Batch { readings, skipping });
    })
}

pub(crate) async fn hook_changed(
    result: std::sync::mpsc::Receiver<Result<(), String>>,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        result.recv().map_err(|_| "The game stopped".to_string())?
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Waits off the UI thread until the game's thread has changed the disc.
pub async fn disc_changed(
    result: std::sync::mpsc::Receiver<Result<(), String>>,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        result
            .recv_timeout(std::time::Duration::from_secs(10))
            .map_err(|_| "the game did not change the disc".to_string())?
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Waits off the UI thread for the live report snapshot. A missed deadline
/// records the result of this request without diagnosing a game freeze.
pub async fn live_summary_wait(
    result: std::sync::mpsc::Receiver<adv_report::RunSummary>,
    settings: adv_report::Settings,
) -> Result<adv_report::RunSummary, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let reply = result.recv_timeout(std::time::Duration::from_millis(1200));
        let mut summary = crate::report::live_snapshot(reply);
        summary.settings = Some(settings);
        summary
    })
    .await
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn test_library(name: &str) -> (PathBuf, Library, String) {
        let dir = std::env::temp_dir().join(format!(
            "adv-playtime-{}-{}-{}",
            std::process::id(),
            name,
            library::now()
        ));
        let _ = fs::remove_dir_all(&dir);
        let exe = dir.join("game.exe");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&exe, b"MZ").unwrap();
        let mut lib = Library::load(dir.join("app")).unwrap();
        let game = lib.add_for_test(&dir, "game.exe", 932, "Game").unwrap();
        (dir, lib, game.id)
    }

    // spec: HOST-LIB-6
    #[test]
    fn playtime_state_preserves_subsecond_remainder_and_excludes_paused_intervals() {
        let t0 = Instant::now();
        let mut state = PlaytimeState::new(false, t0);
        // 1.4s active -> flushes 1s, keeps 0.4s remainder.
        assert_eq!(
            state.take_pending(t0 + Duration::from_millis(1400), 1_400),
            vec![PlaytimeSegment {
                ended: 1_400,
                seconds: 1,
            }]
        );
        // Pause after 0.7s more active -> total remainder is 1.1s, emits 1s stamped at pause.
        state.set_paused(true, t0 + Duration::from_millis(2100), 2_100);
        // 30s paused adds nothing.
        state.set_paused(false, t0 + Duration::from_millis(32_100), 32_100);
        // 0.2s active after resume -> 0.3s total remainder, no extra whole second.
        assert_eq!(
            state.finish(t0 + Duration::from_millis(32_300), 32_300),
            Some(vec![PlaytimeSegment {
                ended: 2_100,
                seconds: 1,
            }])
        );
    }

    // spec: HOST-LIB-6
    #[test]
    fn playtime_state_restores_failed_flush_and_blocks_late_checkpoints_after_finish() {
        let t0 = Instant::now();
        let mut state = PlaytimeState::new(false, t0);
        let first = state.take_pending(t0 + Duration::from_secs(5), 5_000);
        assert_eq!(
            first,
            vec![PlaytimeSegment {
                ended: 5_000,
                seconds: 5,
            }]
        );
        state.restore_pending(first);
        let retried = state.take_pending(t0 + Duration::from_secs(8), 8_000);
        assert_eq!(
            retried,
            vec![
                PlaytimeSegment {
                    ended: 5_000,
                    seconds: 5,
                },
                PlaytimeSegment {
                    ended: 8_000,
                    seconds: 3,
                },
            ]
        );
        assert_eq!(
            state.finish(t0 + Duration::from_secs(10), 10_000),
            Some(vec![PlaytimeSegment {
                ended: 10_000,
                seconds: 2,
            }])
        );
        assert!(!state.has_pending_flush(t0 + Duration::from_secs(50)));
        assert!(
            state
                .take_pending(t0 + Duration::from_secs(50), 50_000)
                .is_empty()
        );
        assert_eq!(state.finish(t0 + Duration::from_secs(50), 50_000), None);
    }

    // spec: HOST-LIB-6
    #[test]
    fn playtime_state_keeps_in_flight_checkpoint_open_until_finished() {
        let t0 = Instant::now();
        let mut state = PlaytimeState::new(false, t0);
        assert!(state.begin_checkpoint(t0 + Duration::from_secs(2)));
        let drained = state.take_pending(t0 + Duration::from_secs(2), 2_000);
        assert_eq!(drained.len(), 1);
        // Second checkpoint still enters while the first flush is in flight.
        assert!(!state.has_pending_flush(t0 + Duration::from_secs(2)));
        assert!(state.begin_checkpoint(t0 + Duration::from_secs(2)));
        state.end_checkpoint();
        state.end_checkpoint();
        assert!(!state.begin_checkpoint(t0 + Duration::from_secs(2)));
    }

    // spec: HOST-LIB-6
    #[test]
    fn playtime_state_preserves_day_segments_across_midnight_retry_and_sleep() {
        use chrono::{Local, TimeZone};
        let (dir, mut lib, game_id) = test_library("midnight-retry");
        let tracker = PlaytimeSession::new(game_id, 99, false);
        let t0 = Instant::now();
        let day1_pause = Local
            .with_ymd_and_hms(2026, 10, 13, 23, 59, 50)
            .unwrap()
            .timestamp_millis() as u64;
        let day2_wake = Local
            .with_ymd_and_hms(2026, 10, 14, 8, 0, 0)
            .unwrap()
            .timestamp_millis() as u64;
        let day2_flush = day2_wake + 20_000;
        {
            let mut state = tracker.inner.state.lock().unwrap();
            *state = PlaytimeState::new(false, t0);
            // Active for 45s before midnight, then paused/sleeping overnight.
            state.set_paused(true, t0 + Duration::from_secs(45), day1_pause);
        }
        // Save fails on day 1; segments stay pending with day 1 timestamp.
        let tmp = dir.join("app/library.json.tmp");
        fs::create_dir(&tmp).unwrap();
        assert!(
            tracker
                .flush_into_library(&mut lib, t0 + Duration::from_secs(45), day1_pause)
                .is_err()
        );
        fs::remove_dir(tmp).unwrap();

        // Resume next morning and play 20s before retrying the checkpoint.
        {
            let mut state = tracker.inner.state.lock().unwrap();
            state.set_paused(false, t0 + Duration::from_secs(28_855), day2_wake);
        }
        tracker
            .flush_into_library(&mut lib, t0 + Duration::from_secs(28_875), day2_flush)
            .unwrap();
        assert_eq!(lib.games[0].play_seconds, 65);
        assert_eq!(lib.games[0].daily["2026-10-13"], 45);
        assert_eq!(lib.games[0].daily["2026-10-14"], 20);
        assert_eq!(lib.games[0].last_played, Some(day2_flush));
        let _ = fs::remove_dir_all(dir);
    }

    // spec: HOST-LIB-6
    #[test]
    fn playtime_state_script_counts_only_after_shown() {
        let t0 = Instant::now();
        let mut hidden = PlaytimeState::new(true, t0);
        assert!(!hidden.has_pending_flush(t0 + Duration::from_secs(10)));
        assert!(
            hidden
                .take_pending(t0 + Duration::from_secs(10), 10_000)
                .is_empty()
        );
        assert_eq!(hidden.finish(t0 + Duration::from_secs(10), 10_000), None);

        let mut shown = PlaytimeState::new(true, t0);
        shown.on_shown(t0 + Duration::from_secs(4));
        // Repeating on_shown does not reset the start point.
        shown.on_shown(t0 + Duration::from_secs(9));
        assert_eq!(
            shown.finish(t0 + Duration::from_secs(12), 12_000),
            Some(vec![PlaytimeSegment {
                ended: 12_000,
                seconds: 8,
            }])
        );
    }

    // spec: HOST-LIB-6
    #[test]
    fn playtime_session_checkpoints_and_finishes_into_library_without_double_counting() {
        let (dir, mut lib, game_id) = test_library("session");
        let tracker = PlaytimeSession::new(game_id.clone(), 42, false);
        let t0 = Instant::now();
        {
            let mut state = tracker.inner.state.lock().unwrap();
            *state = PlaytimeState::new(false, t0);
        }
        let ended = library::now();
        tracker
            .flush_into_library(&mut lib, t0 + Duration::from_secs(12), ended)
            .unwrap();
        assert_eq!(lib.games[0].play_seconds, 12);
        assert_eq!(lib.games[0].sessions.len(), 1);
        let run = LastRun {
            ended: ended + 5_000,
            summary: None,
            error: None,
        };
        tracker
            .finish_into_library(
                &mut lib,
                t0 + Duration::from_secs(17),
                ended + 5_000,
                run.clone(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(lib.games[0].play_seconds, 17);
        assert_eq!(lib.games[0].sessions.len(), 1);
        assert_eq!(lib.games[0].last_run.as_ref(), Some(&run));
        // Late checkpoint after finish is ignored.
        tracker
            .flush_into_library(&mut lib, t0 + Duration::from_secs(100), ended + 90_000)
            .unwrap();
        assert_eq!(lib.games[0].play_seconds, 17);
        let _ = fs::remove_dir_all(dir);
    }
}
