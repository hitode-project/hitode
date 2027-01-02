//! A program on the Wine userland (issue #58). The player keeps its execution
//! owner between games; the CLI selects it with `--wine DIST`.
//! Headless, it runs on this thread; with a window, it is the
//! execution worker behind the same UI as the built-in stack. Either way the
//! guest's windows reach the host natively: dialogs, the menu bar, IME text,
//! focus, activation, minimizing and closing, and the control channel.
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use adv_runtime::wine::session::{
    Config, Host as WineHost, PendingSaves, Session, Session64, SessionOptions, Stop, Win64Options,
};
use adv_runtime::{DebugTarget, DialogEvent, DialogSet, Engine};
use adv_sync::WakeEvent;
use adv_sync::background::LocalSender;
use adv_sync::input::KeyState;

mod modules;

use super::{
    Finished, Options, RunError, control, frontend, json, record::Recorder, save_frame, window,
    window_json,
};

/// How long the guest runs between looks at the host's events when a short
/// polling cadence (subtitles DIB draw flush or headless auto-dialog) is active.
pub(super) const SLICE: Duration = Duration::from_millis(20);
/// Outer execution slice for windowed sessions; frontend input and control
/// commands wake immediately via `WakeEvent::signal_frontend`.
const WINDOWED_SLICE: Duration = Duration::from_millis(100);
/// Outer execution slice for headless sessions when no shorter limit applies.
const HEADLESS_SLICE: Duration = Duration::from_millis(200);
/// How long a closed window waits for the guest to exit by itself.
const CLOSE_GRACE: Duration = Duration::from_secs(2);
/// How often a headless run presses one dialog's default button.
const AUTO_CLICKS: u32 = 3;

/// Minimum settling time after `WM_MOUSEMOVE` or a mouse press is injected into
/// Wine before a dependent press or release runs, covering one 60 Hz logic tick
/// even when rendering runs faster than 60 FPS.
const INPUT_SETTLE_MIN: Duration = Duration::from_millis(16);
/// Hard cap for settling when a guest spins without presenting or going idle.
const INPUT_SETTLE_MAX: Duration = Duration::from_millis(80);
/// Short slice while waiting for `ProcessEvents` to drain a barrier input so
/// transitions into settling notice injection promptly without adding a full
/// 20 ms slice of latency.
const INPUT_INJECT_SLICE: Duration = Duration::from_millis(4);
/// Safety valve if a guest completely stops pumping Win32 messages.
const INPUT_INJECT_CAP: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PointerTarget {
    Frame,
    Window(u32),
}

impl PointerTarget {
    fn as_runtime(self) -> adv_runtime::Pointer {
        match self {
            Self::Frame => adv_runtime::Pointer::Frame,
            Self::Window(window) => adv_runtime::Pointer::Window(window),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SequencedInput {
    target: PointerTarget,
    message: u32,
    wparam: u32,
    lparam: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BarrierKind {
    /// A position-changing `WM_MOUSEMOVE` with no buttons held was queued;
    /// hold any subsequent mouse press until the guest has observed the new
    /// cursor position (prevents zero-hover double-triggering on direct taps).
    Hover,
    /// A mouse press was queued; hold a subsequent mouse release until the
    /// press has been injected and settled so stalls never collapse clicks to 0 ms.
    Press,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BarrierPhase {
    AwaitingInject {
        since: Instant,
    },
    Settling {
        since: Instant,
        frame_before: u64,
        idle_before: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Barrier {
    kind: BarrierKind,
    phase: BarrierPhase,
}

#[derive(Clone, Copy, Debug)]
struct GuestProgress {
    now: Instant,
    move_pending: bool,
    button_pending: bool,
    presented_frames: u64,
    idle_waits: u64,
}

/// Execution-side FIFO sequencer that prevents same-batch `WM_MOUSEMOVE` +
/// `WM_LBUTTONDOWN` (or `Press` + `Release`) coalescing inside Wine's
/// `ProcessEvents` while keeping trackpad, desktop, same-spot double-taps, and
/// continuous mouse motion at zero added latency.
#[derive(Default)]
struct InputSequencer {
    pending: VecDeque<SequencedInput>,
    last_cursor: Option<(PointerTarget, u32)>,
    barrier: Option<Barrier>,
}

impl InputSequencer {
    fn is_mouse_move(message: u32) -> bool {
        message == 0x200
    }

    fn is_mouse_press(message: u32) -> bool {
        matches!(message, 0x201 | 0x203 | 0x204 | 0x206 | 0x207 | 0x209)
    }

    fn is_mouse_release(message: u32) -> bool {
        matches!(message, 0x202 | 0x205 | 0x208)
    }

    fn blocked_by(barrier: BarrierKind, message: u32) -> bool {
        match barrier {
            BarrierKind::Hover => Self::is_mouse_press(message),
            BarrierKind::Press => Self::is_mouse_release(message),
        }
    }

    fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.last_cursor = None;
        self.barrier = None;
    }

    /// Maximum time the execution loop should run before checking this
    /// sequencer again while inputs are waiting behind a barrier.
    fn next_wait(&self, now: Instant) -> Option<Duration> {
        if self.pending.is_empty() {
            return None;
        }
        let barrier = self.barrier?;
        Some(match barrier.phase {
            BarrierPhase::AwaitingInject { since } => {
                let remaining =
                    INPUT_INJECT_CAP.saturating_sub(now.saturating_duration_since(since));
                remaining.min(INPUT_INJECT_SLICE)
            }
            BarrierPhase::Settling { since, .. } => {
                let elapsed = now.saturating_duration_since(since);
                if elapsed < INPUT_SETTLE_MIN {
                    INPUT_SETTLE_MIN - elapsed
                } else {
                    INPUT_SETTLE_MAX
                        .saturating_sub(elapsed)
                        .min(INPUT_SETTLE_MIN)
                }
            }
        })
    }

    fn push<E>(
        &mut self,
        input: SequencedInput,
        now: Instant,
        mut dispatch: impl FnMut(SequencedInput) -> Result<bool, E>,
    ) -> Result<(), E> {
        if !self.pending.is_empty() {
            self.pending.push_back(input);
            return Ok(());
        }
        if let Some(barrier) = self.barrier
            && Self::blocked_by(barrier.kind, input.message)
        {
            self.pending.push_back(input);
            return Ok(());
        }
        let queued = dispatch(input)?;
        self.after_dispatch(input, queued, now);
        Ok(())
    }

    fn advance<E>(
        &mut self,
        progress: GuestProgress,
        mut dispatch: impl FnMut(SequencedInput) -> Result<bool, E>,
    ) -> Result<(), E> {
        if let Some(mut barrier) = self.barrier {
            match barrier.phase {
                BarrierPhase::AwaitingInject { since } => {
                    let still_pending = match barrier.kind {
                        BarrierKind::Hover => progress.move_pending,
                        BarrierKind::Press => progress.button_pending,
                    };
                    if !still_pending
                        || progress.now.saturating_duration_since(since) >= INPUT_INJECT_CAP
                    {
                        barrier.phase = BarrierPhase::Settling {
                            since: progress.now,
                            frame_before: progress.presented_frames,
                            idle_before: progress.idle_waits,
                        };
                        self.barrier = Some(barrier);
                    }
                }
                BarrierPhase::Settling {
                    since,
                    frame_before,
                    idle_before,
                } => {
                    let elapsed = progress.now.saturating_duration_since(since);
                    let active_settled =
                        progress.presented_frames > frame_before && elapsed >= INPUT_SETTLE_MIN;
                    let idle_settled = progress.idle_waits > idle_before;
                    let timed_out = elapsed >= INPUT_SETTLE_MAX;
                    if active_settled || idle_settled || timed_out {
                        self.barrier = None;
                    }
                }
            }
        }
        while let Some(&front) = self.pending.front() {
            if let Some(barrier) = self.barrier
                && Self::blocked_by(barrier.kind, front.message)
            {
                break;
            }
            let input = self.pending.pop_front().unwrap();
            let queued = dispatch(input)?;
            self.after_dispatch(input, queued, progress.now);
        }
        Ok(())
    }

    fn after_dispatch(&mut self, input: SequencedInput, queued: bool, now: Instant) {
        if Self::is_mouse_move(input.message) {
            let pos = (input.target, input.lparam);
            let changed = self.last_cursor != Some(pos);
            self.last_cursor = Some(pos);
            // Only arm a hover barrier for unpressed position changes; drags
            // (`wparam & 0x73 != 0`) and stationary moves pass through freely.
            if queued && changed && input.wparam & 0x73 == 0 {
                self.barrier = Some(Barrier {
                    kind: BarrierKind::Hover,
                    phase: BarrierPhase::AwaitingInject { since: now },
                });
            }
        } else if Self::is_mouse_press(input.message) {
            self.last_cursor = Some((input.target, input.lparam));
            if queued {
                self.barrier = Some(Barrier {
                    kind: BarrierKind::Press,
                    phase: BarrierPhase::AwaitingInject { since: now },
                });
            }
        } else if Self::is_mouse_release(input.message) {
            self.last_cursor = Some((input.target, input.lparam));
        }
    }
}

/// What the session gets from the shell before the process starts.
struct Host {
    capture: Option<adv_device::frame::Waker>,
    background: LocalSender,
    gpu: Option<adv_device::gpu::Gpu>,

    pacer: Option<super::frame_pacer::HostPacer>,
}

/// Imports a `.reg` file or runs a `.bat` / `.cmd` registry restore script in
/// the game's Wine environment (same prefix, drive letter, discs and code page).
pub(crate) fn import_registry(
    environment: &mut WineHost,
    options: &Options,
    dist: &Path,
    file: &Path,
) -> Result<adv_runtime::wine::session::RegistryReport, String> {
    let (prefix, debug, codepage) = facts(options)?;
    let config = config(options, dist, &prefix, &debug, codepage, "", None);
    environment.import_registry(&config, file)
}

/// Exports portable save-tracked registry subtrees from the Wine prefix.
pub(crate) fn export_registry_trees(
    environment: &mut WineHost,
    options: &Options,
    dist: &Path,
    logical_keys: &[String],
) -> Result<std::collections::BTreeMap<String, adv_runtime::wine::session::RegistryTree>, String> {
    let (prefix, debug, codepage) = facts(options)?;
    let config = config(options, dist, &prefix, &debug, codepage, "", None);
    environment.export_registry_trees(&config, logical_keys)
}

/// Replaces managed save-tracked registry subtrees in the Wine prefix.
pub(crate) fn restore_registry_trees(
    environment: &mut WineHost,
    options: &Options,
    dist: &Path,
    managed_roots: &[String],
    trees: &std::collections::BTreeMap<String, adv_runtime::wine::session::RegistryTree>,
) -> Result<usize, String> {
    let (prefix, debug, codepage) = facts(options)?;
    let config = config(options, dist, &prefix, &debug, codepage, "", None);
    environment.restore_registry_trees(&config, managed_roots, trees)
}

/// Runs `run`, which ends its session, between the registry watch and settle
/// of the script `options` start (WINE-SES-11), and returns what it wrote.
fn watching_registry<R, E: From<String>>(
    environment: &mut WineHost,
    options: &Options,
    dist: &Path,
    run: impl FnOnce(&mut WineHost) -> Result<R, E>,
) -> Result<(R, Option<adv_runtime::wine::session::RegistryReport>), E> {
    let (prefix, debug, codepage) = facts(options).map_err(E::from)?;
    let config = config(options, dist, &prefix, &debug, codepage, "", None);
    let watch = environment
        .watch_registry(&config, &session_options(options))
        .map_err(E::from)?;
    let result = run(environment)?;
    let report = watch
        .map(|watch| environment.settle_registry(&config, &watch))
        .transpose()
        .map_err(E::from)?;
    Ok((result, report))
}

/// Settles a completed session's write journal into portable save locations
/// against the host's flushed Wine server (WINE-SES-16).
fn settle_saves(
    environment: &mut WineHost,
    options: &Options,
    dist: &Path,
    pending: &adv_runtime::wine::session::PendingSaves,
) -> Option<adv_runtime::wine::session::SaveObservation> {
    let settled = (|| -> Result<adv_runtime::wine::session::SaveObservation, String> {
        let (prefix, debug, codepage) = facts(options)?;
        let config = config(options, dist, &prefix, &debug, codepage, "", None);
        environment.settle_saves(&config, pending)
    })();
    let obs = match settled {
        Ok(obs) => obs,
        Err(error) => {
            eprintln!("warning: save registry verification failed: {error}");
            pending.settle_offline()
        }
    };
    (!obs.is_empty()).then_some(obs)
}

/// The programs setups installed on the prefix of `options` (WINE-SES-14).
pub(crate) fn installed(
    environment: &mut WineHost,
    options: &Options,
    dist: &Path,
) -> Result<Vec<adv_runtime::wine::session::Installed>, String> {
    let (prefix, debug, codepage) = facts(options)?;
    let config = config(options, dist, &prefix, &debug, codepage, "", None);
    environment.installed(&config, &session_options(options))
}

/// The prefix, `WINEDEBUG` and code page a session of `options` runs with.
fn facts(options: &Options) -> Result<(std::path::PathBuf, String, u32), String> {
    let prefix = match &options.wine_prefix {
        Some(prefix) => prefix.clone(),
        None => options
            .data_dir
            .parent()
            .unwrap_or(Path::new("."))
            .join("wine"),
    };
    let prefix = std::path::absolute(prefix).map_err(|e| e.to_string())?;
    let debug = std::env::var("WINEDEBUG").unwrap_or_default();
    let codepage = match options.codepage {
        Some(codepage) => codepage,
        None => options.detect_codepage().map_err(|e| e.to_string())?,
    };
    Ok((prefix, debug, codepage))
}

fn config<'a>(
    options: &'a Options,
    dist: &'a Path,
    prefix: &'a Path,
    debug: &'a str,
    codepage: u32,
    fonts: &'a str,
    stdout: Option<std::os::fd::RawFd>,
) -> Config<'a> {
    Config {
        dist,
        prefix,
        drive: options.wine_drive.as_deref(),
        locale: adv_runtime::wine::session::locale(codepage),
        fonts,
        exe: options.exe.as_deref(),
        width: options.width,
        height: options.height,
        jit: options.jit,
        debug,
        stdout,
    }
}

fn session_options(options: &Options) -> SessionOptions {
    use adv_runtime::wine::session::{Image, Program};
    SessionOptions {
        fonts: adv_runtime::FontOverrides {
            families: options.font_families.clone(),
            antialiased: options.font_smoothing,
        },
        font_files: options.font_files.clone(),
        cdroms: options.cdroms.clone(),
        network: options.network.clone(),
        install_dir: options.install_dir.clone(),
        main_arguments: options.main_arguments.clone(),
        program: options.program.as_ref().map(|program| Program {
            arguments: program.arguments.clone(),
            output: options
                .console
                .as_ref()
                .map(|console| console.output.as_raw_fd()),
            input: options
                .console
                .as_ref()
                .map(|console| console.input.as_raw_fd()),
            ..Program::new(match &program.image {
                crate::ProgramImage::Guest(path) => Image::Guest(path.clone()),
                crate::ProgramImage::Host(path) => Image::Host(path.clone()),
            })
        }),
        replacements: Vec::new(),
        profile: options.system.profile(),
        sound_bank: options.system.sound_bank.clone(),
        mono_dir: options.mono_dir.clone(),
    }
}

fn held_input(keys: &Arc<KeyState>) -> Arc<dyn Fn() -> bool + Send + Sync> {
    let keys = keys.clone();
    Arc::new(move || {
        keys.any_pressed()
            && (0..256).any(|vk| !matches!(vk, 0x11 | 0xa2 | 0xa3) && keys.get(vk) & 0x80 != 0)
    })
}

fn start(
    environment: &mut WineHost,
    options: &Options,
    dist: &Path,
    wake: WakeEvent,
    keys: &Arc<KeyState>,
    host: Host,
) -> Result<Session, String> {
    let (prefix, debug, codepage) = facts(options)?;
    let config = config(
        options,
        dist,
        &prefix,
        &debug,
        codepage,
        adv_runtime::wine::session::HOST_FONTS,
        Some(libc::STDOUT_FILENO),
    );
    let gpu_wake = wake.clone();
    let skip = options.time_skip_source(&wake, keys);
    let codec_kernels = options.codec_kernels;
    let fonts = session_options(options);
    let startup_code_index = prepare_session_code_index(options, None);
    let warm_observer = options.warm_code_index_observer.clone();
    let started = environment.start(&config, wake.clone(), &fonts, move |machine| {
        if let Some(waker) = host.capture {
            machine.ext.insert(waker);
        }
        Session::install_codec_kernels(machine, codec_kernels);
        machine.cpu.set_background_sender(host.background)?;
        options.configure_machine(machine)?;
        install_session_code_index(machine, warm_observer.as_ref(), startup_code_index);
        if let Some(pacer) = host.pacer {
            if let Some(vsync) = &pacer.vsync {
                machine.ext.insert(vsync.clone());
            }
            let keys = pacer.keys.clone();
            machine
                .sys
                .set_frame_pacer(Some(Arc::new(pacer)), Some(keys));
        }
        Session::configure_graphics(machine, options.d3d9_sm3, Some(options.gpu_cache_dir()));
        if let Some(gpu) = host.gpu {
            Session::attach_gpu(machine, gpu, gpu_wake)?;
        }

        Ok(())
    });
    let mut session = started.map_err(|error| {
        if adv_runtime::wine::session::is_wide_image_error(&error) {
            crate::arch::wide_child_error()
        } else {
            error
        }
    })?;
    session.set_time_skip_source(skip, Some(held_input(keys)));
    attach_target_code_index_hooks(&mut session);
    Ok(session)
}

fn display_timings_requested(options: &Options) -> bool {
    options.frame_budget
        || options.profile
        || options.host_profile.is_some()
        || options.schedule_profile.is_some()
        || super::debug::requested(options.debug)
}

/// What a Win64 session gets from the shell: the GPU it draws with, the display
/// it presents to and the event that wakes it.
struct Host64 {
    keys: Arc<KeyState>,
    capture: Option<adv_device::frame::Waker>,
    gpu: Option<adv_device::gpu::Gpu>,
    pacer: Option<super::frame_pacer::HostPacer>,
    wake: WakeEvent,
    /// A display no window shows, which lasts as long as the session.
    _display: Option<adv_device::gpu::Gpu>,
}

impl Host64 {
    #[cfg(any(target_os = "macos", target_os = "android"))]
    fn headless(options: &Options) -> Result<Self, String> {
        let wake = WakeEvent::new().map_err(|e| e.to_string())?;
        let mut startup = crate::display::headless(
            options.gpu_software,
            (options.width, options.height),
            wake.clone(),
            Some(options.gpu_health_dir()),
        )?;
        if display_timings_requested(options) {
            startup.set_timings(true);
        }
        let display = startup.start()?;
        let gpu = options.headless_gpu.then(|| display.fork()).transpose();
        Ok(Self {
            keys: Arc::default(),
            capture: Some(display.waker()),
            gpu: gpu.map_err(|e| e.to_string())?,
            pacer: None,
            wake,
            _display: Some(display),
        })
    }

    fn windowed(
        options: &Options,
        worker: &mut frontend::Worker,
        wake: WakeEvent,
        keys: Arc<KeyState>,
    ) -> Result<Self, String> {
        let gpu = worker.display.take().map(|mut startup| {
            if options.tuning.is_some_and(|t| t.damage_overlay) {
                startup.debug_settings().damage(true);
            }
            if display_timings_requested(options) {
                startup.set_timings(true);
            }
            startup.start()
        });
        let gpu = gpu.transpose()?;
        let pacer = super::frame_pacer::HostPacer {
            vsync: worker.vsync.take(),
            cadence_origin: worker.cadence_origin.take(),
            keys: keys.clone(),
            origin: Instant::now(),
        };
        Ok(Self {
            keys,
            capture: gpu.as_ref().map(|gpu| gpu.waker()),
            gpu,
            pacer: Some(pacer),
            wake,
            _display: None,
        })
    }

    /// The options of a session that presents here.
    fn options<'a>(&mut self, options: &'a Options) -> Win64Options<'a> {
        let (capture, pacer) = (self.capture.take(), self.pacer.take());
        Win64Options {
            graphics: true,
            time_skip: options.time_skip_source(&self.wake, &self.keys),
            held_input: Some(held_input(&self.keys)),
            gpu: self.gpu.take(),
            wake: Some(self.wake.clone()),
            configure: Some(Box::new(move |services| {
                if let Some(capture) = capture {
                    services.ext.insert(capture);
                }
                if let Some(pacer) = pacer {
                    if let Some(vsync) = &pacer.vsync {
                        services.ext.insert(vsync.clone());
                    }
                    services.services.set_frame_pacer(Some(Arc::new(pacer)));
                }
                adv_runtime::wine::codec::install(&mut services.ext, options.codec_kernels);
                let cache = options.gpu_cache_dir();
                Session64::configure_graphics(&mut services.ext, options.d3d9_sm3, Some(cache));
                Ok(())
            })),
            ..session_options(options).into()
        }
    }
}

/// How a Win64 session ended, and what is left of it.
struct Ended64 {
    exit_code: u8,
    summary: adv_report::RunSummary,
    #[cfg(test)]
    code_index: crate::CodeIndexTelemetry,
    #[cfg(any(target_os = "macos", target_os = "android"))]
    frames: u64,
    saves: Option<PendingSaves>,
}

/// Headless Win64 Wine session on `Host::start_amd64_with_options`.
#[cfg(any(target_os = "macos", target_os = "android"))]
fn run_amd64(options: &Options, dist: &Path, meta: &crate::PeMetadata) -> Result<u8, String> {
    crate::arch::check_win64_wine_dist(dist, meta)?;
    crate::execution::raise_open_file_limit();
    super::panic_report::watch(options, false);
    let started = Instant::now();
    let ended = run_amd64_session(
        &mut WineHost::default(),
        options,
        dist,
        meta,
        None,
        Host64::headless(options)?,
        started,
    )
    .map_err(|e| e.message)?;
    eprintln!(
        "wine(amd64): exit {} after {:.2}s, {} frames presented",
        ended.exit_code,
        started.elapsed().as_secs_f64(),
        ended.frames,
    );
    Ok(ended.exit_code)
}

struct ActiveCodeIndex {
    cache: Arc<crate::CodeIndexCache>,
    key: crate::CodeCacheKey,
    meta: crate::PeMetadata,
    target_name: Option<String>,
    prior: Option<crate::TranslationIndex>,
    target_pid: Option<u32>,
    observed: BTreeMap<u64, crate::IndexedEntry>,
    dirty: bool,
    retired_finalized: bool,
    persisted_entries: Option<usize>,
}

impl ActiveCodeIndex {
    fn new(
        cache: Arc<crate::CodeIndexCache>,
        key: crate::CodeCacheKey,
        meta: crate::PeMetadata,
        target_name: Option<String>,
        prior: Option<crate::TranslationIndex>,
    ) -> Self {
        Self {
            cache,
            key,
            meta,
            target_name,
            prior,
            target_pid: None,
            observed: BTreeMap::new(),
            dirty: false,
            retired_finalized: false,
            persisted_entries: None,
        }
    }

    /// Whether this run reached enough entries that the stored index lacks.
    /// Runs of the same scenes then stop rewriting the same files.
    fn learned(&self, least: usize) -> bool {
        let stored = self.prior.as_ref().map_or(&[][..], |prior| &prior.entries);
        let known: HashSet<u64> = stored.iter().map(|entry| entry.rva).collect();
        let new = self.observed.keys().filter(|rva| !known.contains(rva));
        self.observed.len() >= least && new.count() > stored.len() / 64
    }

    fn record(&mut self, rva: u64, kind: u8, flags: u8, count: u32) {
        let image_limit = u64::from(self.meta.size_of_image);
        if rva >= image_limit || count == 0 {
            return;
        }
        match self.observed.entry(rva) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(crate::IndexedEntry {
                    rva,
                    kind,
                    flags,
                    sample_count: count,
                });
                self.dirty = true;
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                let existing = slot.get_mut();
                let new_count = existing.sample_count.max(count);
                let new_flags = existing.flags | flags;
                let new_kind = if kind == crate::ENTRY_KIND_NATIVE {
                    kind
                } else {
                    existing.kind
                };
                if (new_count, new_flags, new_kind)
                    != (existing.sample_count, existing.flags, existing.kind)
                {
                    existing.sample_count = new_count;
                    existing.flags = new_flags;
                    existing.kind = new_kind;
                    self.dirty = true;
                }
            }
        }
    }

    fn record_addr(
        &mut self,
        runtime_base: u64,
        runtime_end: u64,
        addr: u64,
        kind: u8,
        flags: u8,
        count: u32,
    ) {
        if addr >= runtime_base && addr < runtime_end {
            self.record(addr - runtime_base, kind, flags, count);
        }
    }

    /// Builds a validated [`TranslationIndex`] strictly from genuinely observed
    /// target-image RVAs. Returns `None` if zero target-specific RVAs were
    /// observed (e.g., Wine exited during bootstrap before entering the target).
    fn build_index(&self) -> Option<crate::TranslationIndex> {
        if self.observed.is_empty() {
            return None;
        }
        let image_limit = u64::from(self.meta.size_of_image);
        let mut by_rva = self.observed.clone();

        // Retain previously validated entries for the same image without duplicating.
        if let Some(prior) = &self.prior
            && prior.image_base == self.meta.image_base
            && prior.entry_rva == self.meta.entry_rva
            && prior.size_of_image == self.meta.size_of_image
        {
            for entry in &prior.entries {
                if entry.rva < image_limit && entry.sample_count > 0 {
                    by_rva.entry(entry.rva).or_insert(*entry);
                }
            }
        }

        let mut entries: Vec<crate::IndexedEntry> = by_rva.into_values().collect();
        entries.sort_unstable_by(|a, b| {
            b.sample_count
                .cmp(&a.sample_count)
                .then_with(|| a.rva.cmp(&b.rva))
        });
        entries.truncate(crate::MAX_INDEX_ENTRIES);
        Some(crate::TranslationIndex {
            image_base: self.meta.image_base,
            entry_rva: self.meta.entry_rva,
            size_of_image: self.meta.size_of_image,
            entries,
        })
    }

    fn flush_to_cache(&mut self) -> Option<usize> {
        if !self.dirty && self.persisted_entries.is_some() {
            return self.persisted_entries;
        }
        let index = self.build_index()?;
        let count = index.entries.len();
        // Safe non-fatal fallback: cache I/O failures never abort a game run.
        if self.cache.store_index_checked(&self.key, &index).is_ok() {
            self.dirty = false;
            self.persisted_entries = Some(count);
        }
        self.persisted_entries
    }

    /// Performs a single terminal flush for a retired target machine and marks
    /// the tracker finalized even if persistence fails with an I/O error so
    /// subsequent child-process slices never retry synchronous disk writes.
    fn flush_and_finalize_retired(&mut self) -> Option<usize> {
        if self.retired_finalized {
            return self.persisted_entries;
        }
        self.retired_finalized = true;
        let persisted = self.flush_to_cache();
        self.dirty = false;
        persisted
    }
}

struct SessionCodeIndex {
    telemetry: crate::CodeIndexTelemetry,
    active: Option<ActiveCodeIndex>,
}

impl SessionCodeIndex {
    fn finalize_retired(&mut self) {
        if let Some(active) = &mut self.active
            && let Some(count) = active.flush_and_finalize_retired()
        {
            self.telemetry.persisted_entries = Some(count);
        }
    }
}

/// Guard attached to the original target machine's `ext`. Chains `context_run`
/// and `context_wait` hooks to sample target-specific RVAs while the target
/// process executes, and flushes captured metadata immediately if Wine retires
/// and drops the target machine when switching to a child process.
struct TargetMachineCodeIndexGuard {
    tracker: Arc<Mutex<SessionCodeIndex>>,
    prev_context_run: Option<fn(&mut adv_machine::Env<'_>)>,
    prev_context_wait:
        Option<fn(&mut adv_machine::Env<'_>) -> Option<adv_machine::outcome::Outcome>>,
}

impl Drop for TargetMachineCodeIndexGuard {
    fn drop(&mut self) {
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tracker.finalize_retired();
    }
}

struct StartupCodeIndex {
    telemetry: crate::CodeIndexTelemetry,
    active: Option<ActiveCodeIndex>,
}

fn prepare_session_code_index(options: &Options, program: Option<&[u8]>) -> StartupCodeIndex {
    let inactive = || StartupCodeIndex {
        telemetry: crate::CodeIndexTelemetry {
            status: if options.no_code_cache {
                crate::CodeIndexLoadStatus::Disabled
            } else {
                crate::CodeIndexLoadStatus::Unavailable
            },
            key_digest: None,
            warm_hints: None,
            persisted_entries: None,
        },
        active: None,
    };
    let Some(cache) = options.open_code_cache() else {
        return inactive();
    };
    let Some(path) = crate::arch::host_target_path(options) else {
        return inactive();
    };
    // Win64 has the entire file in hand. A second open could name a
    // different program from the one the loader is about to map.
    let (meta, key) = if let Some(bytes) = program {
        let Ok(meta) = crate::inspect_pe_bytes(bytes) else {
            return inactive();
        };
        let key = crate::CodeCacheKey::current(meta.arch, crate::sha256_bytes(bytes));
        (meta, key)
    } else {
        let Some(meta) = crate::arch::inspect_pe_file(path).ok().and_then(Result::ok) else {
            return inactive();
        };
        let Some(key) = options.target_code_cache_key(meta.arch) else {
            return inactive();
        };
        (meta, key)
    };
    let key_digest = key.digest();
    let target_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned);
    let (status, warm_hints, prior) = match cache
        .load_validated_index_checked(&key, |index| index.validate_for_image(&key, &meta))
    {
        Ok(crate::CacheLookup::Hit((index, hints))) => (
            crate::CodeIndexLoadStatus::WarmHit {
                entries: hints.len(),
            },
            Some(hints),
            Some(index),
        ),
        Ok(crate::CacheLookup::Miss) => (crate::CodeIndexLoadStatus::ColdMiss, None, None),
        Ok(crate::CacheLookup::RecoveredCorrupt(reason)) => (
            crate::CodeIndexLoadStatus::RecoveredCorrupt(reason),
            None,
            None,
        ),
        Err(_) => (crate::CodeIndexLoadStatus::Unavailable, None, None),
    };
    StartupCodeIndex {
        telemetry: crate::CodeIndexTelemetry {
            status,
            key_digest: Some(key_digest),
            warm_hints,
            persisted_entries: None,
        },
        active: Some(ActiveCodeIndex::new(
            Arc::new(cache),
            key,
            meta,
            target_name,
            prior,
        )),
    }
}

fn install_session_code_index(
    machine: &mut adv_machine::Machine<adv_runtime::Cpu>,
    observer: Option<&crate::WarmIndexConsumer>,
    startup: StartupCodeIndex,
) -> Arc<Mutex<SessionCodeIndex>> {
    if let Some(hints) = &startup.telemetry.warm_hints {
        machine.ext.insert(hints.clone());
        if let Some(consumer) = observer {
            consumer(hints);
        }
    }
    machine.ext.insert(startup.telemetry.clone());
    let tracker = Arc::new(Mutex::new(SessionCodeIndex {
        telemetry: startup.telemetry,
        active: startup.active,
    }));
    machine.ext.insert(TargetMachineCodeIndexGuard {
        tracker: Arc::clone(&tracker),
        prev_context_run: None,
        prev_context_wait: None,
    });
    tracker
}

fn attach_target_code_index_hooks(session: &mut Session) {
    let target_pid = session.main_process;
    let Some(guard) = session
        .machine
        .ext
        .try_get_mut::<TargetMachineCodeIndexGuard>()
    else {
        return;
    };
    {
        let mut tracker = guard
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(active) = &mut tracker.active {
            active.target_pid = Some(target_pid);
        } else {
            return;
        }
    }
    let prev_run = session
        .machine
        .sys
        .context_run
        .replace(code_index_context_run);
    let prev_wait = session
        .machine
        .sys
        .context_wait
        .replace(code_index_context_wait);
    if let Some(guard) = session
        .machine
        .ext
        .try_get_mut::<TargetMachineCodeIndexGuard>()
    {
        guard.prev_context_run = prev_run;
        guard.prev_context_wait = prev_wait;
    }
}

fn session_code_index_handle(session: &Session) -> Option<Arc<Mutex<SessionCodeIndex>>> {
    session
        .machine
        .ext
        .try_get::<TargetMachineCodeIndexGuard>()
        .map(|guard| Arc::clone(&guard.tracker))
}

fn code_index_context_run(env: &mut adv_machine::Env<'_>) {
    let (prev, tracker) = match env.ext.try_get::<TargetMachineCodeIndexGuard>() {
        Some(guard) => (guard.prev_context_run, Some(Arc::clone(&guard.tracker))),
        None => (None, None),
    };
    if let Some(prev) = prev {
        prev(env);
    }
    if let Some(tracker) = tracker {
        observe_target_env(env, &tracker, false);
    }
}

fn code_index_context_wait(
    env: &mut adv_machine::Env<'_>,
) -> Option<adv_machine::outcome::Outcome> {
    let (prev, tracker) = match env.ext.try_get::<TargetMachineCodeIndexGuard>() {
        Some(guard) => (guard.prev_context_wait, Some(Arc::clone(&guard.tracker))),
        None => (None, None),
    };
    if let Some(tracker) = tracker {
        observe_target_env(env, &tracker, true);
    }
    prev.and_then(|prev| prev(env))
}

/// Resolves the target executable's live runtime `[base, end)` span in guest
/// memory from `PEB.ImageBaseAddress`, `adv_nt::identity::Images`, and
/// `sys.images`. Returns `None` if the target PE is not mapped yet.
fn resolve_target_runtime_span<G: adv_runtime::wine::session::GuestExt + ?Sized>(
    cpu: &G,
    sys: &adv_machine::Sys,
    ext: &adv_machine::Ext,
    meta: &crate::PeMetadata,
    target_name: Option<&str>,
) -> Option<(u64, u64)> {
    let image_limit = u64::from(meta.size_of_image);
    if image_limit == 0 {
        return None;
    }
    let peb_base = (sys.peb != 0)
        .then(|| cpu.read_u32(sys.peb + 8).ok())
        .flatten()
        .filter(|&base| base != 0);
    let clamp_span = |base: u32, size: u32| -> (u64, u64) {
        let base = u64::from(base);
        let size = if size == 0 {
            image_limit
        } else {
            u64::from(size).min(image_limit)
        };
        (base, base.saturating_add(size))
    };

    if let Some(images) = ext.try_get::<adv_runtime::wine::session::Images>() {
        if let Some(module) = peb_base
            .and_then(|base| images.containing(base))
            .filter(|module| !module.is_distribution())
        {
            return Some(clamp_span(module.base, module.size));
        }
        if let Some(name) = target_name
            && let Some(module) = images.0.values().find(|module| {
                !module.is_distribution()
                    && module
                        .path
                        .as_deref()
                        .and_then(|p| p.file_name())
                        .and_then(|f| f.to_str())
                        .is_some_and(|f| f.eq_ignore_ascii_case(name))
            })
        {
            return Some(clamp_span(module.base, module.size));
        }
    }

    if let Some(image) = peb_base
        .and_then(|base| sys.images.iter().find(|img| img.base == base))
        .or_else(|| {
            target_name.and_then(|name| {
                sys.images
                    .iter()
                    .find(|img| img.name.eq_ignore_ascii_case(name))
            })
        })
    {
        return Some(clamp_span(image.base, image.size));
    }

    if let Some(base) = peb_base {
        let is_distribution = ext
            .try_get::<adv_runtime::wine::session::Images>()
            .and_then(|images| images.containing(base))
            .is_some_and(|module| module.is_distribution());
        if !is_distribution {
            return Some(clamp_span(base, meta.size_of_image));
        }
    }

    None
}

fn observe_target_env(
    env: &adv_machine::Env<'_>,
    tracker: &Arc<Mutex<SessionCodeIndex>>,
    on_wait: bool,
) {
    let mut guard = tracker
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(active) = &mut guard.active else {
        return;
    };
    if active.target_pid.is_some_and(|pid| pid != env.sys.pid) {
        return;
    }
    let Some((runtime_base, runtime_end)) = resolve_target_runtime_span(
        env.cpu,
        env.sys,
        env.ext,
        &active.meta,
        active.target_name.as_deref(),
    ) else {
        return;
    };

    if on_wait {
        let caller = env.caller();
        if caller != 0 {
            active.record_addr(
                runtime_base,
                runtime_end,
                u64::from(caller),
                crate::ENTRY_KIND_CALLER_SITE,
                crate::ENTRY_FLAG_WARM_HINT,
                1,
            );
        }
        // `sys.recent` is populated only when `sys.diagnostics() != 0`
        // (tracing, observing, stats, frame_budget or call_limit).
        let mut recent_counts: BTreeMap<u32, u32> = BTreeMap::new();
        for &(_ctx, _thunk, caller) in env.sys.recent.iter() {
            let pc = u64::from(caller);
            if caller != 0 && pc >= runtime_base && pc < runtime_end {
                *recent_counts.entry(caller).or_insert(0) = recent_counts
                    .get(&caller)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1);
            }
        }
        for (caller, count) in recent_counts {
            active.record_addr(
                runtime_base,
                runtime_end,
                u64::from(caller),
                crate::ENTRY_KIND_CALLER_SITE,
                crate::ENTRY_FLAG_WARM_HINT,
                count,
            );
        }
    }

    if let Some(branch) = env.cpu.last_indirect_branch() {
        active.record_addr(
            runtime_base,
            runtime_end,
            u64::from(branch.source),
            crate::ENTRY_KIND_INTERPRETED,
            crate::ENTRY_FLAG_WARM_HINT,
            1,
        );
        active.record_addr(
            runtime_base,
            runtime_end,
            u64::from(branch.target),
            crate::ENTRY_KIND_INTERPRETED,
            crate::ENTRY_FLAG_WARM_HINT,
            1,
        );
    }

    for fault in [&env.sys.first_cpu_fault, &env.sys.latest_cpu_fault]
        .into_iter()
        .flatten()
    {
        active.record_addr(
            runtime_base,
            runtime_end,
            u64::from(fault.fault.pc),
            crate::ENTRY_KIND_INTERPRETED,
            crate::ENTRY_FLAG_WARM_HINT,
            1,
        );
    }
}

fn observe_target_machine(
    machine: &adv_machine::Machine<adv_runtime::Cpu>,
    tracker: &Arc<Mutex<SessionCodeIndex>>,
) {
    let mut guard = tracker
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(active) = &mut guard.active else {
        return;
    };
    if active.target_pid.is_some_and(|pid| pid != machine.sys.pid) {
        return;
    }
    let Some((runtime_base, runtime_end)) = resolve_target_runtime_span(
        &machine.cpu,
        &machine.sys,
        &machine.ext,
        &active.meta,
        active.target_name.as_deref(),
    ) else {
        return;
    };

    // 1. Per-PC CPU profile samples inside [runtime_base, runtime_end);
    //    mark compiled ONLY when `sample.native_entries > 0`.
    for (pc, sample) in machine.cpu.profile() {
        let total = sample
            .native_entries
            .saturating_add(sample.interpreter_entries);
        let sample_count = u32::try_from(total).unwrap_or(u32::MAX);
        let compiled = sample.native_entries > 0;
        let kind = if compiled {
            crate::ENTRY_KIND_NATIVE
        } else {
            crate::ENTRY_KIND_INTERPRETED
        };
        let flags = crate::ENTRY_FLAG_WARM_HINT
            | if compiled {
                crate::ENTRY_FLAG_COMPILED
            } else {
                0
            };
        active.record_addr(
            runtime_base,
            runtime_end,
            u64::from(pc),
            kind,
            flags,
            sample_count,
        );
    }

    // 2. Host-call caller return addresses inside the target PE
    //    (recorded by `adv-machine` only when `machine.sys.diagnostics() != 0`).
    //    Image-load registrations (`sys.redirects`, `sys.direct_bodies`) are
    //    deliberately NOT recorded without execution evidence.
    let mut recent_counts: BTreeMap<u32, u32> = BTreeMap::new();
    for &(_ctx, _thunk, caller) in machine.sys.recent.iter() {
        let pc = u64::from(caller);
        if caller != 0 && pc >= runtime_base && pc < runtime_end {
            *recent_counts.entry(caller).or_insert(0) = recent_counts
                .get(&caller)
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
        }
    }
    for (caller, count) in recent_counts {
        active.record_addr(
            runtime_base,
            runtime_end,
            u64::from(caller),
            crate::ENTRY_KIND_CALLER_SITE,
            crate::ENTRY_FLAG_WARM_HINT,
            count,
        );
    }

    // 4. Slow-path / interpreter exit and fault sites genuinely observed inside
    //    the target PE (recorded conservatively as interpreted, never compiled).
    for (eip, counts) in machine.cpu.executor().slow_path_sites() {
        let total = counts[0]
            .saturating_add(counts[1])
            .saturating_add(counts[2]);
        let sample_count = u32::try_from(total).unwrap_or(u32::MAX);
        active.record_addr(
            runtime_base,
            runtime_end,
            u64::from(eip),
            crate::ENTRY_KIND_INTERPRETED,
            crate::ENTRY_FLAG_WARM_HINT,
            sample_count,
        );
    }

    // 5. Current target EIP, last committed indirect branch, verified stack
    //    return addresses, and recorded CPU fault PCs strictly inside [base, end).
    active.record_addr(
        runtime_base,
        runtime_end,
        u64::from(machine.cpu.executor().state.eip),
        crate::ENTRY_KIND_INTERPRETED,
        crate::ENTRY_FLAG_WARM_HINT,
        1,
    );
    if let Some(branch) = machine.cpu.executor().state.last_indirect_branch.observed() {
        active.record_addr(
            runtime_base,
            runtime_end,
            u64::from(branch.source),
            crate::ENTRY_KIND_INTERPRETED,
            crate::ENTRY_FLAG_WARM_HINT,
            1,
        );
        active.record_addr(
            runtime_base,
            runtime_end,
            u64::from(branch.target),
            crate::ENTRY_KIND_INTERPRETED,
            crate::ENTRY_FLAG_WARM_HINT,
            1,
        );
    }
    for addr in adv_runtime::wine::session::current_stack_addresses(machine, 32) {
        active.record_addr(
            runtime_base,
            runtime_end,
            u64::from(addr),
            crate::ENTRY_KIND_CALLER_SITE,
            crate::ENTRY_FLAG_WARM_HINT,
            1,
        );
    }
    for fault in [&machine.sys.first_cpu_fault, &machine.sys.latest_cpu_fault]
        .into_iter()
        .flatten()
    {
        active.record_addr(
            runtime_base,
            runtime_end,
            u64::from(fault.fault.pc),
            crate::ENTRY_KIND_INTERPRETED,
            crate::ENTRY_FLAG_WARM_HINT,
            1,
        );
    }
}

fn observe_session_code_index(session: &Session, tracker: Option<&Arc<Mutex<SessionCodeIndex>>>) {
    let Some(tracker) = tracker else {
        return;
    };
    let target_pid = {
        let guard = tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(active) = &guard.active else {
            return;
        };
        if active.retired_finalized {
            return;
        }
        active.target_pid
    };
    let mut saw_target = false;
    session.debug_processes(|machine| {
        if target_pid.is_none_or(|pid| machine.sys.pid == pid) {
            saw_target = true;
            observe_target_machine(machine, tracker);
        }
    });
    if !saw_target {
        // Target machine has already retired (e.g., Wine switched to a child);
        // finalize once without attributing child PCs or retrying failed I/O.
        let mut guard = tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.finalize_retired();
    }
}

fn finalize_session_code_index(
    session: &mut Session,
    tracker: Option<&Arc<Mutex<SessionCodeIndex>>>,
) {
    let Some(tracker) = tracker else {
        return;
    };
    observe_session_code_index(session, Some(tracker));
    let telemetry = {
        let mut guard = tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.finalize_retired();
        guard.telemetry.clone()
    };
    session.machine.ext.insert(telemetry);
}

fn observe_session64_code_index(
    session: &Session64,
    tracker: &mut SessionCodeIndex,
    executed_start_rip: Option<u64>,
    observed: &[(u64, u32)],
) {
    let Some(active) = &mut tracker.active else {
        return;
    };
    if active.retired_finalized {
        return;
    }
    let image_limit = u64::from(active.meta.size_of_image);
    if image_limit == 0 {
        return;
    }
    // IL methods run outside the main PE image and have no native RVAs
    // to warm on the next launch.
    if session
        .process
        .images
        .view(session.process.image_base)
        .is_some_and(|v| v.il_only && v.entry == v.base)
    {
        return;
    }
    let runtime_base = session.process.image_base.0;
    let runtime_end = runtime_base.saturating_add(image_limit);
    let is_exec_in_target = |addr: u64| -> bool {
        addr >= runtime_base
            && addr < runtime_end
            && session
                .machine
                .vm
                .memory
                .page_permissions(addr)
                .is_some_and(|p| p.execute)
    };

    for &(addr, hits) in observed {
        if hits > 0 && is_exec_in_target(addr) {
            active.record_addr(
                runtime_base,
                runtime_end,
                addr,
                crate::ENTRY_KIND_NATIVE,
                crate::ENTRY_FLAG_WARM_HINT,
                hits,
            );
        }
    }

    if let Some(rip) = executed_start_rip
        && is_exec_in_target(rip)
    {
        active.record_addr(
            runtime_base,
            runtime_end,
            rip,
            crate::ENTRY_KIND_INTERPRETED,
            crate::ENTRY_FLAG_WARM_HINT,
            1,
        );
    }

    let current_rip = session.machine.state.rip;
    if is_exec_in_target(current_rip) {
        active.record_addr(
            runtime_base,
            runtime_end,
            current_rip,
            crate::ENTRY_KIND_INTERPRETED,
            crate::ENTRY_FLAG_WARM_HINT,
            1,
        );
    }

    // Sample verified executable return addresses currently on the 64-bit guest stack.
    let rsp = session.machine.state.regs[adv_machine::amd64::RSP];
    let stack_top = session.thread.stack.top.0;
    if rsp >= session.thread.stack.limit.0 && rsp < stack_top {
        let mut cursor = rsp;
        let mut slots = 0usize;
        let mut word = [0u8; 8];
        while slots < 32 && cursor.saturating_add(8) <= stack_top {
            if session.machine.vm.memory.read(cursor, &mut word).is_err() {
                break;
            }
            let addr = u64::from_le_bytes(word);
            if is_exec_in_target(addr) {
                active.record_addr(
                    runtime_base,
                    runtime_end,
                    addr,
                    crate::ENTRY_KIND_CALLER_SITE,
                    crate::ENTRY_FLAG_WARM_HINT,
                    1,
                );
            }
            cursor = cursor.saturating_add(8);
            slots += 1;
        }
    }
}

fn code_index_status_name(status: crate::CodeIndexLoadStatus) -> &'static str {
    match status {
        crate::CodeIndexLoadStatus::Disabled => "disabled",
        crate::CodeIndexLoadStatus::Unavailable => "unavailable",
        crate::CodeIndexLoadStatus::ColdMiss => "cold_miss",
        crate::CodeIndexLoadStatus::RecoveredCorrupt(_) => "recovered_corrupt",
        crate::CodeIndexLoadStatus::WarmHit { .. } => "warm_hit",
    }
}

fn host_features_report_fields() -> [String; 2] {
    [
        format!(
            "\"host_features\": {}",
            json(&adv_runtime::HostFeatures::get().to_string())
        ),
        format!(
            "\"host_features_detected\": {}",
            json(&adv_runtime::HostFeatures::detected().to_string())
        ),
    ]
}

fn code_index_report_field(
    code_index: &crate::CodeIndexTelemetry,
    warmed_entries: usize,
) -> String {
    let warm_hint_count = code_index.warm_hints.as_ref().map_or(0, |h| h.len());
    let persisted = code_index
        .persisted_entries
        .map_or_else(|| "null".into(), |count| count.to_string());
    format!(
        "\"code_index\": {{\"status\": {}, \"warm_hints\": {}, \"warmed_entries\": {}, \"persisted_entries\": {}}}",
        json(code_index_status_name(code_index.status)),
        warm_hint_count,
        warmed_entries,
        persisted
    )
}

struct Amd64ReportMetrics {
    windowed: bool,
    started: Instant,
    slices: u64,
    /// Entries of the program's own image translated ahead of the guest.
    warmed_entries: usize,
    /// The report's `module_index` object.
    modules: String,
    frames: Frames64,
    interpreter_fallbacks: u64,
    /// The members of the report's `audio` object.
    audio: String,
    scene_gate: String,
    snapshot: Option<(u32, u32, u64)>,
}

/// The frames a Win64 session presented, seen after each slice.
#[derive(Clone, Copy, Default)]
struct Frames64 {
    presented: u64,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl Frames64 {
    fn observe(&mut self, presented: u64) {
        if presented != self.presented {
            let now = Instant::now();
            self.presented = presented;
            self.first.get_or_insert(now);
            self.last = Some(now);
        }
    }
}

fn report_amd64(
    options: &Options,
    meta: &crate::PeMetadata,
    metrics: &Amd64ReportMetrics,
    outcome: &Outcome,
    code_index: &crate::CodeIndexTelemetry,
) -> String {
    let mut fields = vec![
        format!("\"exe\": {}", json(&options.started())),
        format!("\"guest_arch\": {}", json(meta.arch.as_str())),
        format!("\"pe_format\": {}", json(meta.arch.pe_format())),
        format!("\"pe_subsystem\": {}", json(meta.subsystem.as_str())),
        format!("\"windowed\": {}", metrics.windowed),
        format!(
            "\"backend\": {}",
            json(if options.jit { "jit" } else { "interpreter" })
        ),
        format!("\"stop_reason\": {}", json(outcome.reason)),
        format!(
            "\"guest_exit_code\": {}",
            outcome
                .exit_code
                .map_or_else(|| "null".into(), |code| code.to_string())
        ),
        format!(
            "\"failure\": {}",
            outcome
                .failure
                .as_deref()
                .map_or_else(|| "null".into(), json)
        ),
        format!(
            "\"elapsed_seconds\": {:.6}",
            metrics.started.elapsed().as_secs_f64()
        ),
        format!(
            "\"screenshot_error\": {}",
            outcome
                .screenshot_error
                .as_deref()
                .map_or_else(|| "null".into(), json)
        ),
        format!(
            "\"first_frame_seconds\": {}",
            metrics.frames.first.map_or_else(
                || "null".into(),
                |at| format!("{:.6}", at.duration_since(metrics.started).as_secs_f64())
            )
        ),
        // The Win32 report's name for it, then the counter's own.
        format!("\"frames\": {}", metrics.frames.presented),
        format!("\"frames_presented\": {}", metrics.frames.presented),
        format!(
            "\"interpreter_fallbacks\": {}",
            metrics.interpreter_fallbacks
        ),
        format!("\"slices\": {}", metrics.slices),
        format!("\"audio\": {{{}}}", metrics.audio),
        format!("\"scene_gate\": {}", metrics.scene_gate),
    ];
    if let Some((width, height, hash)) = metrics.snapshot {
        fields.push(format!(
            "\"width\": {width}, \"height\": {height}, \"frame_fnv1a64\": \"{hash:016x}\""
        ));
    }
    fields.extend(host_features_report_fields());
    fields.push(code_index_report_field(code_index, metrics.warmed_entries));
    fields.push(format!("\"module_index\": {}", metrics.modules));
    if let Some((live, peak)) = crate::heap::usage() {
        fields.push(format!("\"live_heap_bytes\": {live}"));
        fields.push(format!("\"peak_heap_bytes\": {peak}"));
    }
    format!("{{\n  {}\n}}\n", fields.join(",\n  "))
}

fn write_amd64_report(path: &Path, report: &str) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(path, report).map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
fn build_amd64_run_summary(
    options: &Options,
    outcome: Option<&Outcome>,
    user_closed: bool,
    user_force_closed: bool,
    is_live_snapshot: bool,
    started: Instant,
    frames: Frames64,
    headless: bool,
) -> adv_report::RunSummary {
    let elapsed = started.elapsed();
    let failure = outcome.and_then(|outcome| {
        if let Some((panic, stack)) = crate::panic_report::take_last_panic() {
            let mut report = super::empty_failure(adv_report::FailureKind::HostPanic, elapsed);
            report.panic = Some(panic);
            report.stack = stack;
            Some(report)
        } else {
            super::report_failure(
                outcome.failure.as_deref(),
                outcome.exit_code,
                None,
                None,
                elapsed,
            )
        }
    });
    let stop = if is_live_snapshot {
        adv_report::StopReason::LiveSnapshot
    } else if user_force_closed {
        adv_report::StopReason::UserForceClose
    } else if failure
        .as_ref()
        .is_some_and(|f| f.kind == adv_report::FailureKind::HostPanic)
    {
        adv_report::StopReason::Panic
    } else if outcome.is_some_and(|o| o.failure.is_some()) {
        if failure
            .as_ref()
            .is_some_and(|f| f.kind == adv_report::FailureKind::HostError)
        {
            adv_report::StopReason::HostError
        } else {
            adv_report::StopReason::GuestFailure
        }
    } else if user_closed || outcome.is_some_and(|o| o.reason == "host_window_closed") {
        adv_report::StopReason::UserClose
    } else {
        adv_report::StopReason::GuestExit
    };
    let ended = elapsed.as_millis() as u64;
    let since = |at: Instant| at.duration_since(started).as_millis() as u64;
    adv_report::RunSummary {
        run: Some(adv_report::RunInfo {
            jit: options.jit,
            stop,
            exit_code: outcome.and_then(|o| o.exit_code).map(|c| format!("{c:#x}")),
            processes: 1,
            failed_is_child: false,
            crash: None,
            dialogs_shown: 0,
            present_size: None,
        }),
        failure,
        hang: None,
        diagnostics: None,
        graphics: None,
        settings: headless.then(|| super::report_settings(options, None, None)),
        api_gaps: None,
        perf: None,
        timeline: Some(adv_report::Timeline {
            window: None,
            frame: frames.first.map(since),
            audio: None,
            video: None,
            input: None,
            frames: frames.presented,
            last_frame: frames.last.map(since),
            end: ended,
        }),
    }
}

/// Boots and drives a live Win64 `Session64` with persistent `CodeIndexCache`
/// startup warming and post-execution observation.
fn run_amd64_session(
    environment: &mut WineHost,
    options: &Options,
    dist: &Path,
    meta: &crate::PeMetadata,
    mut worker: Option<frontend::Worker>,
    mut host: Host64,
    started: Instant,
) -> Result<Ended64, RunError> {
    crate::arch::check_win64_wine_dist(dist, meta)
        .map_err(|e| RunError::from_message(e, started.elapsed()))?;
    let (prefix, debug, codepage) =
        facts(options).map_err(|e| RunError::from_message(e, started.elapsed()))?;
    let mut cfg = config(
        options,
        dist,
        &prefix,
        &debug,
        codepage,
        adv_runtime::wine::session::HOST_FONTS,
        worker.is_none().then_some(libc::STDOUT_FILENO),
    );
    // Support both `--exe` and `--program <host-pe64.exe>` launch paths.
    // A disc's setup keeps the game folder, if there is one.
    if let Some(exe) = crate::arch::host_target_path(options) {
        cfg.exe = Some(exe);
    }

    let wake = host.wake.clone();
    let mut startup = None;
    let mut native_options = host.options(options);
    native_options.program_observer = Some(Box::new(|bytes| {
        let index = prepare_session_code_index(options, Some(bytes));
        if let Some(hints) = &index.telemetry.warm_hints
            && let Some(consumer) = &options.warm_code_index_observer
        {
            consumer(hints);
        }
        startup = Some(index);
    }));
    let mut modules = modules::Modules::observe(&mut native_options, options.open_code_cache());
    let mut session = environment
        .start_amd64_with_options(&cfg, native_options, |_, _| Ok(()))
        .map_err(|e| RunError::from_message(e, started.elapsed()))?;
    let mut startup_code_index = startup.expect("program observed before mapping");
    let main = session.process.image_base.0;
    let size = startup_code_index
        .active
        .as_ref()
        .map_or(meta, |index| &index.meta)
        .size_of_image;
    let main = main..main.saturating_add(size.into());
    if let Some(hints) = &startup_code_index.telemetry.warm_hints {
        modules.add_program(&session, hints);
    }

    if let Some(active) = &mut startup_code_index.active {
        active.target_pid = Some(session.process.pid);
    }
    let mut tracker = SessionCodeIndex {
        telemetry: startup_code_index.telemetry,
        active: startup_code_index.active,
    };

    let mut audio = super::audio::AudioOutput::from_stream(
        options.audio,
        worker.is_none(),
        session.audio_stream(),
    );
    // The guest produces the next interactive frame on this thread.
    let _execution = adv_sync::interactive::enter(adv_sync::interactive::Role::Execution);
    let exec_started = Instant::now();
    let wall_deadline = options
        .seconds
        .and_then(|seconds| exec_started.checked_add(Duration::from_secs_f64(seconds)));
    let mut performance = super::performance::Performance::default();
    let mut outcome = Outcome::default();
    let mut user_closed = false;
    let mut user_force_closed = false;
    let mut suspension = super::Suspension::default();
    let mut frames = Frames64::default();
    let mut gate = control::SceneGate::default();
    let mut slices: u64 = 0;
    let mut close_at: Option<Instant> = None;
    let mut subtitles = super::subtitles::Subtitles::default();
    let keys = &host.keys;
    let mut control = options
        .control_stdin
        .then(|| control::Control::start(wake.clone(), keys.clone()))
        .transpose()
        .map_err(|e| RunError::from_message(e, started.elapsed()))?;
    let auto_delay = options
        .auto_dialog_ms
        .map(|ms| Duration::from_millis(ms.into()));
    let mut auto = AutoDialog::default();

    'run: loop {
        wake.clear_frontend();
        if let Some(worker) = worker.as_mut() {
            if worker.stopped() {
                if worker.force_closed() {
                    user_force_closed = true;
                    outcome.reason = "host_window_closed";
                    break 'run;
                }
                return Err(RunError::from_message(
                    "UI stopped while the guest was running",
                    started.elapsed(),
                ));
            }
            while let Some(event) = worker.next_input(&mut performance) {
                match event {
                    window::Event::Close => {
                        user_closed = true;
                        suspension.apply(&mut audio, None, Some(false), |paused| {
                            session.set_suspended(paused);
                        });
                        if session.close() {
                            close_at.get_or_insert_with(Instant::now);
                        } else {
                            outcome.reason = "host_window_closed";
                            break 'run;
                        }
                    }
                    window::Event::ForceClose => {
                        user_force_closed = true;
                        outcome.reason = "host_window_closed";
                        break 'run;
                    }
                    window::Event::Paused(value) => {
                        suspension.apply(&mut audio, None, Some(value), |paused| {
                            session.set_suspended(paused);
                        });
                    }
                    window::Event::AudioSuspended(sleeping) => {
                        suspension.apply(&mut audio, Some(sleeping), None, |paused| {
                            session.set_suspended(paused);
                        });
                    }
                    window::Event::Volume(percent) => audio.set_volume(percent),
                    window::Event::AudioDuck(ducked) => audio.set_ducked(ducked),
                    window::Event::ReportSnapshot(reply) => {
                        let _ = reply.send(build_amd64_run_summary(
                            options, None, false, false, true, started, frames, false,
                        ));
                    }
                    window::Event::SaveSnapshot(reply) => {
                        let _ = reply.send(session.clone_save_journal());
                    }
                    window::Event::Screenshot(path, reply) => {
                        let saved = session.capture(|frame| save_frame(&path, frame));
                        let _ = reply.send(saved.flatten());
                    }
                    window::Event::Input {
                        message,
                        wparam,
                        lparam,
                    }
                    | window::Event::WindowInput {
                        message,
                        wparam,
                        lparam,
                        ..
                    } => {
                        let pointer = match event {
                            window::Event::WindowInput { window, .. } => {
                                adv_runtime::Pointer::Window(window)
                            }
                            _ => adv_runtime::Pointer::Frame,
                        };
                        if matches!(message, 0x201..=0x208) {
                            frontend::update_keys(keys, message, wparam, lparam);
                        }
                        session
                            .input_at(pointer, message, wparam, lparam)
                            .map_err(|e| RunError::from_message(e, started.elapsed()))?;
                    }
                    window::Event::Text(text, reply) => {
                        let _ = reply.send(session.text(&text));
                    }
                    window::Event::FocusLost => {
                        keys.release_all();
                        session.release_input();
                    }
                    window::Event::Menu(event) => {
                        session.menu_event(event);
                    }
                    window::Event::Dialog(event) => {
                        session.dialog_event(event);
                    }
                    #[cfg(target_os = "macos")]
                    window::Event::PopupMouseButtons { window, pressed } => {
                        session
                            .release_mouse_buttons(window, pressed)
                            .map_err(|e| RunError::from_message(e, started.elapsed()))?;
                        for key in [1, 2, 4] {
                            if pressed & key == 0 && keys.get(key) != 0 {
                                keys.set(key, false);
                            }
                        }
                    }
                    window::Event::Disc(_, _, reply) => {
                        let _ = reply.send(Err(
                            "disc switching is not supported in Win64 sessions".into(),
                        ));
                    }
                    window::Event::Subtitles(sink) => {
                        subtitles.subscribe(&mut session, sink, codepage);
                    }
                    window::Event::SubtitleDelay(ms) => {
                        subtitles.hook_delay = Some(Duration::from_millis(ms.into()));
                    }
                    window::Event::TextHook(code, reply) => {
                        let _ = reply.send(subtitles.set_hook(&mut session, &code, codepage));
                    }
                    _ => {}
                }
            }
        }

        if worker.is_some() || control.is_some() || auto_delay.is_some() {
            session.refresh_ui();
        }
        if let Some(worker) = worker.as_mut() {
            let bar = session.menu_bar();
            if worker.needs_menu(bar.key) {
                worker.publish_menu(bar);
            }
            worker.publish_dialogs(session.dialogs());
        }
        let mut gate_wait = None;
        if let Some(controller) = control.as_mut() {
            for command in controller.drain_frozen(gate.frozen()) {
                if let control::Command::AwaitFrame(spec) = command {
                    arm_gate(
                        &mut gate,
                        spec,
                        &mut session,
                        keys,
                        options.headless,
                        frames.presented,
                    );
                    continue;
                }
                let close = matches!(command, control::Command::Close);
                let result = match command {
                    control::Command::Capture(path) => session
                        .capture(|frame| {
                            frames.observe(frame.frames);
                            save_frame(&path, frame)
                        })
                        .flatten()
                        .map(|_| format!("capture {}", path.display())),
                    control::Command::Resume => {
                        gate.resume(Instant::now()).map(|_| "resume".into())
                    }
                    control::Command::Report(path) => session
                        .capture(|f| {
                            frames.observe(f.frames);
                            (f.width, f.height, super::checksum(&f.bgra))
                        })
                        .and_then(|snapshot| {
                            let metrics = Amd64ReportMetrics {
                                windowed: worker.is_some(),
                                started,
                                slices,
                                modules: modules.json(&session, main.clone()),
                                warmed_entries: session.prepared_entries(main.clone()).placed,
                                frames,
                                interpreter_fallbacks: session.interpreter_fallbacks(),
                                audio: audio.json_fields(),
                                scene_gate: gate.json(),
                                snapshot: Some(snapshot),
                            };
                            let report = report_amd64(
                                options,
                                meta,
                                &metrics,
                                &Outcome {
                                    reason: "checkpoint",
                                    ..Default::default()
                                },
                                &tracker.telemetry,
                            );
                            write_amd64_report(&path, &report)
                                .map(|_| format!("report {}", path.display()))
                        }),
                    control::Command::Memory(..) | control::Command::ResetMetrics => {
                        Err("unsupported Win64 control command".into())
                    }
                    command => answer(&mut session, command, frames.presented),
                };
                if close && let Some(completion) = gate.close(frames.presented, Instant::now()) {
                    complete_gate(completion, &mut session, keys);
                }
                control::acknowledge(result);
                if close {
                    user_closed = true;
                    suspension.apply(&mut audio, None, Some(false), |paused| {
                        session.set_suspended(paused);
                    });
                    if session.input_view().top != 0 {
                        close_at.get_or_insert_with(Instant::now);
                        if let Some(worker) = worker.as_mut() {
                            worker.hide();
                        }
                    } else {
                        outcome.reason = "host_window_closed";
                        break 'run;
                    }
                }
            }
            if gate.pending() {
                let serial = frames.presented;
                let completion = if gate.wants_frame(serial) {
                    let start = Instant::now();
                    match session.capture(|frame| {
                        gate.frame_capture(start.elapsed());
                        frames.observe(frame.frames);
                        gate.observe(frame.frames, frame.width, &frame.bgra, Instant::now())
                    }) {
                        Ok(completion) => completion,
                        Err(error) => gate.abort(&error, serial, Instant::now()),
                    }
                } else {
                    gate.observe(serial, 0, &[], Instant::now())
                };
                if let Some(completion) = completion {
                    complete_gate(completion, &mut session, keys);
                }
                gate_wait = gate.remaining(Instant::now());
            }
            if gate.frozen() {
                let closing = close_at.map(|at| CLOSE_GRACE.saturating_sub(at.elapsed()));
                if closing == Some(Duration::ZERO) {
                    outcome.reason = "host_window_closed";
                    break 'run;
                }
                let remaining =
                    wall_deadline.map(|limit| limit.saturating_duration_since(Instant::now()));
                if remaining == Some(Duration::ZERO) {
                    outcome.reason = "time_limit";
                    break 'run;
                }
                if !controller.has_pending() {
                    wake.wait(remaining.into_iter().chain(closing).min())
                        .map_err(|e| RunError::from_message(e.to_string(), started.elapsed()))?;
                }
                continue;
            }
        }
        if let Some(delay) = auto_delay {
            auto.answer(delay, &mut session, Instant::now());
        }
        if suspension.paused {
            wake.wait(None)
                .map_err(|e| RunError::from_message(e.to_string(), started.elapsed()))?;
            continue;
        }
        audio.update();
        if options
            .frames
            .is_some_and(|limit| frames.presented >= limit)
        {
            outcome.reason = "frame_limit";
            break 'run;
        }
        if close_at.is_some_and(|at| at.elapsed() >= CLOSE_GRACE) {
            outcome.reason = "host_window_closed";
            break 'run;
        }

        let base_slice = if auto_delay.is_some() {
            SLICE
        } else if worker.is_some() {
            WINDOWED_SLICE
        } else {
            HEADLESS_SLICE
        };
        let mut slice = match wall_deadline {
            Some(limit) => {
                let remaining = limit.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    outcome.reason = "time_limit";
                    break 'run;
                }
                base_slice.min(remaining)
            }
            None => base_slice,
        };
        if let Some(at) = close_at {
            slice = slice.min(CLOSE_GRACE.saturating_sub(at.elapsed()));
        }

        let now = Instant::now();
        let slice = subtitles
            .deadline(now + slice)
            .saturating_duration_since(now);
        session
            .machine
            .set_execution_budget(Some(gate_wait.map_or(slice, |wait| slice.min(wait))));
        modules.prepare(&mut session);
        let rip_before = session.machine.state.rip;
        let stop = if options.frames.is_some() || gate_wait.is_some() {
            session.run_ui()
        } else {
            session.run()
        };
        if let Some(controller) = control.as_mut() {
            controller.after_guest_step(!wake.frontend_pending());
        }
        slices = slices.saturating_add(1);
        frames.observe(session.frames_presented());
        subtitles.update(&mut session, frames.presented, keys);
        let executed_start = (session.machine.state.rip != rip_before).then_some(rip_before);
        observe_session64_code_index(&session, &mut tracker, executed_start, &[]);

        match stop {
            Stop::Paused => continue,
            Stop::Exited(code) => {
                outcome.reason = "guest_exit";
                outcome.exit_code = Some(code);
                break 'run;
            }
            Stop::Failed(error) => {
                outcome.reason = "guest_failure";
                outcome.failure = Some(error);
                break 'run;
            }
        }
    }

    if let Some(completion) = gate.abort(
        "guest stopped before target",
        frames.presented,
        Instant::now(),
    ) {
        complete_gate(completion, &mut session, keys);
    }
    let mut missing_runtime = false;
    if !user_closed
        && !user_force_closed
        && frames.presented == 0
        && outcome.failure.is_none()
        && outcome.exit_code.is_some_and(|code| code != 0)
        && session.missing_dotnet_runtime(outcome.exit_code)
    {
        outcome.failure = Some(format!("{MISSING_DLL}mscoree.dll"));
        missing_runtime = true;
    }

    if tracker.active.is_some() || modules.has_indices() {
        let observed = session.observed_entries();
        observe_session64_code_index(&session, &mut tracker, None, &observed);
        modules.finish(&observed, |base| session.image_mapping(base));
        tracker.finalize_retired();
    }
    let code_index_telemetry = tracker.telemetry;

    outcome.screenshot_error = options.screenshot.as_ref().and_then(|path| {
        let saved = session.capture(|frame| save_frame(path, frame));
        saved.flatten().err()
    });
    if let Some(path) = &options.report {
        let report_metrics = Amd64ReportMetrics {
            windowed: worker.is_some(),
            started,
            slices,
            modules: modules.json(&session, main.clone()),
            warmed_entries: session.prepared_entries(main.clone()).placed,
            frames,
            interpreter_fallbacks: session.interpreter_fallbacks(),
            audio: audio.json_fields(),
            scene_gate: gate.json(),
            snapshot: None,
        };
        let snapshot = report_amd64(
            options,
            meta,
            &report_metrics,
            &outcome,
            &code_index_telemetry,
        );
        write_amd64_report(path, &snapshot)
            .map_err(|e| RunError::from_message(e, started.elapsed()))?;
    }

    if let Some(error) = &outcome.failure {
        eprintln!("wine(amd64): {error}");
    }

    let exit_code = if outcome.failure.is_some() {
        1
    } else {
        outcome.exit_code.unwrap_or(0) as u8
    };
    let summary = build_amd64_run_summary(
        options,
        Some(&outcome),
        user_closed,
        user_force_closed,
        false,
        started,
        frames,
        worker.is_none(),
    );
    if let Some(error) = outcome.screenshot_error {
        // All of them, even those a snapshot has shown the player's front end.
        let saves = session.take_save_journal();
        let saves = saves.map(|pending| pending.settle_offline());
        return Err(RunError::new(error, summary).with_saves(saves.filter(|s| !s.is_empty())));
    }
    if missing_runtime && let Some(error) = outcome.failure {
        let saves = session.take_save_journal();
        let saves = saves.map(|pending| pending.settle_offline());
        return Err(RunError::new(error, summary).with_saves(saves.filter(|s| !s.is_empty())));
    }
    Ok(Ended64 {
        exit_code,
        summary,
        #[cfg(test)]
        code_index: code_index_telemetry,
        #[cfg(any(target_os = "macos", target_os = "android"))]
        frames: frames.presented,
        saves: session.take_save_journal(),
    })
}

/// Windowed Win64 Wine session, which presents on the UI's GPU.
#[allow(clippy::too_many_arguments)]
fn run_execution_amd64(
    environment: &mut WineHost,
    options: &Options,
    dist: &Path,
    meta: &crate::PeMetadata,
    mut worker: frontend::Worker,
    wake: WakeEvent,
    keys: Arc<KeyState>,
    started: Instant,
) -> Result<Finished, RunError> {
    crate::arch::check_win64_wine_dist(dist, meta)
        .map_err(|e| RunError::from_message(e, started.elapsed()))?;
    super::panic_report::watch(options, true);
    let host = Host64::windowed(options, &mut worker, wake, keys)
        .map_err(|e| RunError::from_message(e, started.elapsed()))?;
    let ended = run_amd64_session(
        environment,
        options,
        dist,
        meta,
        Some(worker),
        host,
        started,
    )?;
    // The session has ended, so its registry can settle.
    let saves = ended
        .saves
        .and_then(|pending| settle_saves(environment, options, dist, &pending));
    Ok(Finished {
        exit_code: ended.exit_code,
        summary: ended.summary,
        registry: None,
        saves,
        missing_fonts: Vec::new(),
    })
}

#[cfg(any(target_os = "macos", target_os = "android"))]
pub(super) fn run(options: &Options, dist: &Path) -> Result<u8, String> {
    match crate::arch::route_target(options)? {
        crate::TargetRoute::Win32(_) => {}
        crate::TargetRoute::Win64(meta) => return run_amd64(options, dist, &meta),
    }
    crate::execution::raise_open_file_limit();
    let wake = WakeEvent::new().map_err(|e| e.to_string())?;
    let mut background =
        adv_sync::background::Builder::new(wake.clone()).map_err(|e| e.to_string())?;
    let sender = background
        .sender_with_capacity_wake(8, 8, wake.clone())
        .map_err(|e| e.to_string())?;
    let mut service = background.start().map_err(|e| e.to_string())?;
    let result = (|| {
        let mut display_startup = crate::display::headless(
            options.gpu_software,
            (options.width, options.height),
            wake.clone(),
            Some(options.gpu_health_dir()),
        )?;
        if display_timings_requested(options) {
            display_startup.set_timings(true);
        }
        let debug_display =
            super::debug::requested(options.debug).then(|| display_startup.debug_settings());
        let display_gpu = display_startup.start()?;
        let gpu = if options.headless_gpu {
            let gpu = display_gpu.fork().map_err(|e| e.to_string())?;

            Some(gpu)
        } else {
            None
        };
        let host = Host {
            capture: Some(display_gpu.waker()),
            background: sender.into_local(),
            gpu,

            pacer: None,
        };
        super::panic_report::watch(options, false);
        let debugger = super::debug::start(options, false, wake.clone(), debug_display);
        let keys = Arc::new(KeyState::default());
        let started = Instant::now();
        let ((code, frames), registry) = watching_registry::<_, String>(
            &mut WineHost::default(),
            options,
            dist,
            |environment| {
                let session = start(environment, options, dist, wake.clone(), &keys, host)?;
                let (code, session, _) =
                    drive(options, session, None, &keys, &wake, debugger, started)
                        .map_err(|e| e.message)?;
                Ok((code, session.presented_frames()))
            },
        )?;
        eprintln!(
            "wine: exit {code} after {:.2}s, {frames} frames presented",
            started.elapsed().as_secs_f64(),
        );
        if let Some(registry) = registry {
            eprintln!(
                "wine: the script wrote {} registry entries, {} of them for 32-bit programs",
                registry.entries, registry.normalized_wow64
            );
        }
        Ok(code)
    })();
    service.shutdown();
    result
}

/// The execution worker of a windowed run: the guest presents through the
/// UI's frame mailbox on the UI's GPU.
pub(super) fn run_execution(
    environment: &mut WineHost,
    options: &Options,
    dist: &Path,
    mut worker: frontend::Worker,
    wake: WakeEvent,
    keys: Arc<KeyState>,
    background: adv_sync::background::Sender,
) -> Result<Finished, RunError> {
    let started = Instant::now();
    match crate::arch::route_target(options)
        .map_err(|e| RunError::from_message(e, started.elapsed()))?
    {
        crate::TargetRoute::Win32(_) => {}
        crate::TargetRoute::Win64(meta) => {
            return run_execution_amd64(
                environment,
                options,
                dist,
                &meta,
                worker,
                wake,
                keys,
                started,
            );
        }
    }
    super::panic_report::watch(options, true);
    let debug_display = super::debug::requested(options.debug)
        .then(|| {
            worker
                .display
                .as_ref()
                .map(|startup| startup.debug_settings())
        })
        .flatten();
    let gpu = worker
        .display
        .take()
        .map(|mut startup| {
            if options.tuning.is_some_and(|t| t.damage_overlay) {
                startup.debug_settings().damage(true);
            }
            if display_timings_requested(options) {
                startup.set_timings(true);
            }
            startup.start()
        })
        .transpose()
        .map_err(|e| RunError::from_message(e, started.elapsed()))?;
    let pacer = super::frame_pacer::HostPacer {
        vsync: worker.vsync.take(),
        cadence_origin: worker.cadence_origin.take(),
        keys: keys.clone(),
        origin: Instant::now(),
    };
    let host = Host {
        capture: gpu.as_ref().map(|g| g.waker()),
        background: background.into_local(),

        gpu,

        pacer: Some(pacer),
    };
    let debugger = super::debug::start(options, true, wake.clone(), debug_display);
    let ((exit_code, summary, pending_saves, missing_fonts), registry) =
        watching_registry::<_, RunError>(environment, options, dist, |environment| {
            let session = start(environment, options, dist, wake.clone(), &keys, host)
                .map_err(|e| RunError::from_message(e, started.elapsed()))?;
            // The session ends before the registry and save journal settle.
            let (exit_code, mut session, summary) = drive(
                options,
                session,
                Some(worker),
                &keys,
                &wake,
                debugger,
                started,
            )?;
            let pending_saves = session.take_save_journal();
            let missing_fonts = session.unresolved_fonts();
            drop(session);
            Ok((exit_code, summary, pending_saves, missing_fonts))
        })?;
    let saves =
        pending_saves.and_then(|pending| settle_saves(environment, options, dist, &pending));
    Ok(Finished {
        exit_code,
        summary,
        registry,
        saves,
        missing_fonts,
    })
}

/// Headless answers to dialogs: each one's default button, pressed once its
/// dialog has waited the configured time, at most [`AUTO_CLICKS`] times.
#[derive(Default)]
struct AutoDialog {
    seen: HashMap<u32, (Instant, u32)>,
}

impl AutoDialog {
    fn answer(&mut self, delay: Duration, session: &mut impl ControlSession, now: Instant) {
        let set = session.dialogs();
        self.seen
            .retain(|hwnd, _| set.dialogs.iter().any(|dialog| dialog.target.hwnd == *hwnd));
        for dialog in set.dialogs.iter().filter(|dialog| dialog.enabled) {
            let (since, clicks) = self.seen.entry(dialog.target.hwnd).or_insert((now, 0));
            if *clicks >= AUTO_CLICKS || now < *since + delay * (*clicks + 1) {
                continue;
            }
            let buttons: Vec<_> = dialog
                .controls
                .iter()
                .filter(|control| {
                    control.target.parent == dialog.target.hwnd
                        && control.class.eq_ignore_ascii_case("Button")
                        && control.style & 0xf <= 1
                        && control.visible
                        && control.enabled
                })
                .collect();
            let pick = buttons
                .iter()
                .find(|button| button.style & 0xf == 1)
                .or_else(|| buttons.iter().find(|button| button.target.id == 1))
                .or_else(|| buttons.first());
            if let Some(button) = pick {
                *clicks += 1;
                log::info!(
                    "headless: pressing [{}] in window \"{}\"",
                    button.text,
                    dialog.text
                );
                session.dialog_event(DialogEvent::Click(button.target));
            }
        }
    }
}

struct Metrics {
    audio: super::audio::AudioOutput,
    since: Instant,
    first_frame_seconds: Option<f64>,
    start_frame: u64,
    performance: super::performance::Performance,
    gate: control::SceneGate,
}

impl Metrics {
    fn new(audio: super::audio::AudioOutput) -> Self {
        Self {
            audio,
            since: Instant::now(),
            first_frame_seconds: None,
            start_frame: 0,
            performance: super::performance::Performance::default(),
            gate: control::SceneGate::default(),
        }
    }
}

fn arm_gate(
    gate: &mut control::SceneGate,
    spec: control::FrameGateSpec,
    session: &mut impl ControlSession,
    keys: &KeyState,
    headless: bool,
    presented: u64,
) {
    let hold = spec.hold;
    let result = if !headless {
        Err("await-frame requires headless execution".into())
    } else if hold.is_some() && session.input_view().top == 0 {
        Err("await-frame hold has no guest target window".into())
    } else {
        gate.arm(spec, presented, Instant::now())
    };
    if let Err(error) = result {
        control::acknowledge(Err(error));
    } else if let Some(key) = hold {
        keys.set(key, true);
        if let Err(error) = session.input(0x100, key, 1)
            && let Some(completion) = gate.abort(&error, presented, Instant::now())
        {
            complete_gate(completion, session, keys);
        }
    }
}

fn complete_gate(
    completion: control::GateCompletion,
    session: &mut impl ControlSession,
    keys: &KeyState,
) {
    let release = completion.release.map(|key| {
        keys.set(key, false);
        (
            key,
            session.input_view().top != 0 && session.input(0x101, key, 0xc000_0001).is_ok(),
        )
    });
    control::acknowledge(match (completion.result, release) {
        (Ok(message), Some((key, true))) => {
            Ok(format!("{message} release={key} release_posted=true"))
        }
        (Ok(message), None) => Ok(format!("{message} release=none")),
        (Ok(message), Some((key, false))) => Err(format!(
            "{message} release={key} release_posted=false: no guest target window"
        )),
        (Err(message), release) => Err(format!(
            "{message} release={} release_posted={}",
            release.map_or_else(|| "none".into(), |(key, _)| key.to_string()),
            release.is_some_and(|(_, posted)| posted)
        )),
    });
}

fn observe_gate(
    session: &mut Session,
    metrics: &mut Metrics,
) -> Result<Option<control::GateCompletion>, String> {
    let before = metrics.gate.check_duration();
    if metrics
        .gate
        .needs_frame_pixels(session.presented_frames(), session.frame().frames)
    {
        let started = Instant::now();
        session.capture()?;
        metrics.gate.frame_capture(started.elapsed());
    }

    let serial = session.frame().frames;

    let completion = metrics.gate.observe(
        serial,
        session.frame().width,
        &session.frame().bgra,
        Instant::now(),
    );
    if let Some(budget) = &mut session.machine.sys.stats.frame_budget {
        budget.scene_check(metrics.gate.check_duration().saturating_sub(before));
    }
    Ok(completion)
}

/// The shared diagnostic report fields that this stack can measure.
#[derive(Default)]
struct Outcome {
    reason: &'static str,
    exit_code: Option<u32>,
    failure: Option<String>,
    screenshot_error: Option<String>,
}

fn audio_report(session: &Session, output: &super::audio::AudioOutput) -> String {
    let failures = session
        .directsound_create_failures()
        .into_iter()
        .map(|(reason, count)| format!("\"{reason}\": {count}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "\"audio\": {{{}, \"directsound_create_failures\": {{{}}}}}",
        output.json_fields(),
        failures
    )
}

/// The session mixer's PCM counters, shared by every process of the run.
fn pcm_report(session: &Session) -> String {
    let pcm = session.audio_stream().metrics();
    format!(
        concat!(
            "\"pcm\": {{\"queued_blocks\": {}, \"queued_source_frames\": {}, ",
            "\"playback_starts\": {}, \"flushes\": {}, \"ends\": {}, \"removals\": {}, ",
            "\"max_stream_queue_us\": {}, \"missing_stream_frames\": {}, ",
            "\"missing_output_frames\": {}, \"low_lead_events\": {}, ",
            "\"min_lead_ratio_permille\": {}}}"
        ),
        pcm.queued_blocks,
        pcm.queued_source_frames,
        pcm.playback_starts,
        pcm.flushes,
        pcm.ends,
        pcm.removals,
        pcm.max_stream_queue_us,
        pcm.missing_stream_frames,
        pcm.missing_output_frames,
        pcm.low_lead_events,
        pcm.min_lead_ratio_permille,
    )
}

fn report(
    options: &Options,
    session: &Session,
    metrics: &Metrics,
    windowed: bool,
    started: Instant,
    outcome: Option<&Outcome>,
) -> String {
    let frame = session.frame();
    let sys = &session.machine.sys;
    let pe_meta = crate::arch::inspect_target_pe(options);
    let mut fields = vec![
        format!("\"exe\": {}", json(&options.started())),
        format!("\"guest_arch\": {}", json(crate::GuestArch::X86.as_str())),
        format!(
            "\"pe_format\": {}",
            pe_meta
                .as_ref()
                .map_or_else(|| "null".into(), |meta| json(meta.arch.pe_format()))
        ),
        format!(
            "\"pe_subsystem\": {}",
            pe_meta
                .as_ref()
                .map_or_else(|| "null".into(), |meta| json(meta.subsystem.as_str()))
        ),
        format!("\"windowed\": {windowed}"),
        format!(
            "\"backend\": {}",
            json(if options.jit { "jit" } else { "interpreter" })
        ),
        format!(
            "\"stop_reason\": {}",
            json(outcome.map_or("running", |outcome| outcome.reason))
        ),
        format!(
            "\"guest_exit_code\": {}",
            outcome
                .and_then(|outcome| outcome.exit_code)
                .map_or_else(|| "null".into(), |code| code.to_string())
        ),
        format!(
            "\"failure\": {}",
            outcome
                .and_then(|outcome| outcome.failure.as_deref())
                .map_or_else(|| "null".into(), json)
        ),
        format!(
            "\"screenshot_error\": {}",
            outcome
                .and_then(|outcome| outcome.screenshot_error.as_deref())
                .map_or_else(|| "null".into(), json)
        ),
        format!(
            "\"elapsed_seconds\": {:.6}",
            started.elapsed().as_secs_f64()
        ),
        format!(
            "\"first_frame_seconds\": {}",
            metrics
                .first_frame_seconds
                .map_or_else(|| "null".into(), |seconds| format!("{seconds:.6}"))
        ),
        format!(
            "\"frames\": {}",
            session.presented_frames() - metrics.start_frame
        ),
        format!("\"width\": {}, \"height\": {}", frame.width, frame.height),
        format!(
            "\"frame_fnv1a64\": \"{:016x}\"",
            super::checksum(&frame.bgra)
        ),
        format!("\"idle_waits\": {}", session.control_metrics().idle_waits),
        format!(
            "\"idle_wait_seconds\": {:.6}",
            session.control_metrics().wait_time.as_secs_f64()
        ),
        format!("\"guest_contexts\": {}", sys.contexts.len()),
        format!("\"host_calls\": {}", sys.host_calls),
        format!("\"tls_images\": {}", sys.tls_images.len()),
        format!(
            "\"time_skip\": {{\"enabled\": {}, \"jumps\": {}, \"skipped_guest_us\": {}}}",
            options.time_skip, sys.scheduling.active_time_skips, sys.scheduling.active_time_skip_us
        ),
        format!(
            "\"tier0_instructions\": {}",
            session
                .machine
                .cpu
                .tier0_instructions()
                .map_or_else(|| "null".into(), |count| count.to_string())
        ),
        session.machine.cpu.report_fields(),
        format!("\"performance\": {}", metrics.performance.json()),
        audio_report(session, &metrics.audio),
        pcm_report(session),
        format!("\"scene_gate\": {}", metrics.gate.json()),
        format!("\"wine_boundaries\": {}", session.boundaries().json(24)),
    ];
    fields.extend(host_features_report_fields());
    if let Some(code_index) = session.machine.ext.try_get::<crate::CodeIndexTelemetry>() {
        fields.push(code_index_report_field(code_index, 0));
    }
    if let Some((live, peak)) = crate::heap::usage() {
        fields.push(format!("\"live_heap_bytes\": {live}"));
        fields.push(format!("\"peak_heap_bytes\": {peak}"));
    }
    #[cfg(feature = "gpu")]
    if let Some(counters) = adv_runtime::d3d9_counters(&session.machine.ext) {
        let frames = counters.presents.max(1) as f64;
        fields.push(format!(
            concat!(
                "\"d3d9\": {{\"fixed_draws\": {}, \"fixed_shaders_built\": {}, ",
                "\"fixed_shader_cache_hits\": {}, \"draw_key_hashes\": {}, ",
                "\"reused_draws\": {}, \"rested_draws\": {}, ",
                "\"recorded_commands\": {}, \"uncoalesced_gpu_draws\": {}, \"gpu_draws\": {}, ",
                "\"fast_path_draws\": {}, \"general_path_draws\": {}, ",
                "\"recorded_commands_per_frame\": {:.2}, \"uncoalesced_gpu_draws_per_frame\": {:.2}, ",
                "\"gpu_draws_per_frame\": {:.2}, \"fast_path_draws_per_frame\": {:.2}, ",
                "\"general_path_draws_per_frame\": {:.2}, ",
                "\"readback_bytes\": {}, \"readback_bytes_per_frame\": {:.2}}}"
            ),
            counters.fixed_draws,
            counters.fixed_shaders_built,
            counters.fixed_shader_cache_hits,
            counters.draw_key_hashes,
            counters.reused_draws,
            counters.rested_draws,
            counters.recorded_commands,
            counters.uncoalesced_gpu_draws,
            counters.gpu_draws,
            counters.fast_path_draws,
            counters.general_path_draws,
            counters.recorded_commands as f64 / frames,
            counters.uncoalesced_gpu_draws as f64 / frames,
            counters.gpu_draws as f64 / frames,
            counters.fast_path_draws as f64 / frames,
            counters.general_path_draws as f64 / frames,
            counters.readback_bytes,
            counters.readback_bytes as f64 / frames,
        ));
    }
    #[cfg(all(feature = "gpu", feature = "graphics-counters"))]
    {
        let ext = &session.machine.ext;
        if let Some(traffic) =
            adv_runtime::d3d11_traffic(ext).or_else(|| adv_runtime::d3d9_traffic(ext))
        {
            let front = |counters: Option<adv_runtime::D3d9Counters>| {
                counters.map_or_else(
                    || "null".to_owned(),
                    |counters| format!(
                        "{{\"presents\": {}, \"damage_pixels\": {}, \"maps\": {}, \"constant_time_maps\": {}}}",
                        counters.presents, counters.damage_pixels, counters.maps, counters.constant_time_maps
                    ),
                )
            };
            fields.push(format!(
                concat!(
                    "\"graphics_parity\": {{\"submissions\": {}, \"upload_bytes\": {}, \"readback_bytes\": {}, ",
                    "\"expanded_passes\": {}, \"promoted_loads\": {}, \"promoted_stores\": {}, ",
                    "\"d3d9\": {}, \"d3d11\": {}}}"
                ),
                traffic.submissions,
                traffic.upload_bytes,
                traffic.readback_bytes,
                traffic.expanded_passes,
                traffic.promoted_loads,
                traffic.promoted_stores,
                front(adv_runtime::d3d9_counters(ext)),
                front(adv_runtime::d3d11_counters(ext))
            ));
        }
        if let Some(counts) = adv_runtime::d3d11_capture_counters(ext) {
            fields.push(format!(
                concat!(
                    "\"d3d11_captures\": {{\"ring_bytes\": {}, \"captures_reused\": {}, ",
                    "\"buffers_created\": {}, \"image_views_created\": {}, \"device_memory_created\": {}, ",
                    "\"descriptor_sets_allocated\": {}, \"descriptor_set_updates\": {}, \"descriptor_pushes\": {}}}"
                ),
                counts.ring_bytes,
                counts.captures_reused,
                counts.buffers_created,
                counts.image_views_created,
                counts.device_memory_created,
                counts.descriptor_sets_allocated,
                counts.descriptor_set_updates,
                counts.descriptor_pushes,
            ));
        }
        if let Some(counts) = adv_runtime::d3d11_variant_counters(ext) {
            fields.push(format!(
                "\"d3d11_shader_variants\": {{\"hits\": {}, \"misses\": {}, \"last_miss_frame\": {}}}",
                counts.hits, counts.misses, counts.last_miss_frame,
            ));
        }
    }

    let mut codec = adv_runtime::wine::vorbisfile::stats(&session.machine).map_or_else(
        || "{\"provider\": \"guest\"}".into(),
        |s| format!(concat!("{{\"provider\": \"native\", \"opens\": {}, \"failed_opens\": {}, ",
            "\"clears\": {}, \"active_streams\": {}, \"decoded_packets\": {}, \"decoded_frames\": {}, ",
            "\"guest_callbacks\": {}, \"read_callbacks\": {}, \"seek_callbacks\": {}, \"tell_callbacks\": {}, ",
            "\"close_callbacks\": {}, \"callback_bytes\": {}, \"metadata_scans\": {}}}"),
            s.opens, s.failed_opens, s.clears, s.active_streams, s.decoded_packets, s.decoded_frames,
            s.guest_callbacks, s.read_callbacks, s.seek_callbacks, s.tell_callbacks, s.close_callbacks, s.callback_bytes, s.metadata_scans),
    );
    if let Some(selection) = session
        .machine
        .ext
        .try_get::<adv_runtime::wine::vorbisfile::Selection>()
    {
        codec.pop();
        codec.push_str(&format!(
            ", \"selection_reason\": {}}}",
            selection
                .reason
                .as_deref()
                .map_or_else(|| "null".into(), json)
        ));
    }
    if let Some(kernels) = adv_runtime::wine::codec::stats(&session.machine.ext) {
        let theora = kernels.theora;
        let run_ahead = theora.run_ahead;
        codec.pop();
        codec.push_str(&format!(
            concat!(
                ", \"mdct\": {{\"installed\": {}, \"native_calls\": {}, \"verify_calls\": {}, ",
                "\"fallback_calls\": {}, \"compared_floats\": {}, \"max_abs\": {}, ",
                "\"relative_rms\": {}, \"last_rejection\": {}}}, ",
                "\"theora\": {{\"installed\": {}, \"initialized\": {}, \"frames\": {}, \"native_frames\": {}, ",
                "\"compared_bytes\": {}, \"different_bytes\": {}, \"state_mismatches\": {}, ",
                "\"predicted\": {}, \"committed\": {}, \"mismatched\": {}, ",
                "\"mismatched_controls\": {}, \"discarded\": {}, ",
                "\"no_prediction\": {}, \"no_prediction_callback\": {}, \"owner_wait_ns\": {}, ",
                "\"linked\": {}, \"unlinked_wrote\": {}, \"readahead_packets\": {}, ",
                "\"wait_not_started_ns\": {}, \"wait_in_flight_ns\": {}, \"lead_packets_sum\": {}, ",
                "\"reason\": {}}}}}"
            ),
            kernels.installed,
            kernels.native_calls,
            kernels.verify_calls,
            kernels.fallback_calls,
            kernels.compared_floats,
            kernels.max_abs,
            kernels.relative_rms,
            kernels
                .last_rejection
                .as_deref()
                .map_or_else(|| "null".into(), json),
            theora.installed,
            theora.initialized,
            theora.frames,
            theora.native_frames,
            theora.compared_bytes,
            theora.different_bytes,
            theora.state_mismatches,
            run_ahead.predicted,
            run_ahead.committed,
            run_ahead.mismatched,
            run_ahead.mismatched_controls,
            run_ahead.discarded,
            run_ahead.no_prediction,
            run_ahead.no_prediction_callback,
            run_ahead.owner_wait_ns,
            run_ahead.linked,
            run_ahead.unlinked_wrote,
            run_ahead.readahead_packets,
            run_ahead.wait_not_started_ns,
            run_ahead.wait_in_flight_ns,
            run_ahead.lead_packets_sum,
            theora.reason.as_deref().map_or_else(|| "null".into(), json),
        ));
    }
    fields.push(format!("\"codec\": {codec}"));
    let (wmv, video) = adv_runtime::wine::media_diagnostics(&session.machine.ext);
    let last_visible_layer = video.last_visible_layer.map_or_else(
        || "null".into(),
        |layer| {
            format!(
                concat!(
                    "{{\"frame_size\":[{},{}],\"source\":[{},{},{},{}],",
                    "\"destination\":[{},{},{},{}],\"clip\":[{},{},{},{}],",
                    "\"canvas\":[{},{}]}}"
                ),
                layer.frame_width,
                layer.frame_height,
                layer.source[0],
                layer.source[1],
                layer.source[2],
                layer.source[3],
                layer.destination[0],
                layer.destination[1],
                layer.destination[2],
                layer.destination[3],
                layer.clip[0],
                layer.clip[1],
                layer.clip[2],
                layer.clip[3],
                layer.canvas[0],
                layer.canvas[1],
            )
        },
    );
    let wmv_reader_events = wmv
        .reader_events
        .iter()
        .map(|[reader, event, first, second]| format!("[{reader},{event},{first},{second}]"))
        .collect::<Vec<_>>()
        .join(",");
    fields.push(format!(
        concat!(
            "\"native_media\": {{\"wmv\": {{\"readers\": {}, ",
            "\"stream_seek_calls\": {}, \"stream_seek_failures\": {}, ",
            "\"stream_read_calls\": {}, \"stream_read_failures\": {}, ",
            "\"stream_read_bytes\": {}, \"stream_read_empty\": {}, ",
            "\"stream_read_streams_finished\": {}, \"samples\": {}, ",
            "\"compressed_samples\": {}, \"decoded_samples\": {}, \"sample_bytes\": {}, ",
            "\"decoded_frames\": {}, \"decoded_video_frames\": {}, ",
            "\"decode_errors\": {}, \"next_sample_calls\": {}, ",
            "\"next_sample_polls\": {}, \"next_sample_waits\": {}, ",
            "\"next_sample_invalid_args\": {}, \"next_sample_no_stream\": {}, ",
            "\"next_sample_no_data\": {}, \"reader_events\": [{}], ",
            "\"reader_event_drops\": {}}}, ",
            "\"directshow_video\": {{\"published_frames\": {}, \"layer_updates\": {}, ",
            "\"visible_updates\": {}, \"empty_updates\": {}, \"layer_errors\": {}, ",
            "\"last_frame_size\": [{},{}], \"last_visible_layer\": {}}}}}"
        ),
        wmv.readers,
        wmv.stream_seek_calls,
        wmv.stream_seek_failures,
        wmv.stream_read_calls,
        wmv.stream_read_failures,
        wmv.stream_read_bytes,
        wmv.stream_read_empty,
        wmv.stream_read_streams_finished,
        wmv.samples,
        wmv.compressed_samples,
        wmv.decoded_samples,
        wmv.sample_bytes,
        wmv.decode_stats.decoded_frames.load(Ordering::Relaxed),
        wmv.decode_stats
            .decoded_video_frames
            .load(Ordering::Relaxed),
        wmv.decode_stats.decode_errors.load(Ordering::Relaxed),
        wmv.next_sample_calls,
        wmv.next_sample_polls,
        wmv.next_sample_waits,
        wmv.next_sample_invalid_args,
        wmv.next_sample_no_stream,
        wmv.next_sample_no_data,
        wmv_reader_events,
        wmv.reader_event_drops,
        video.published_frames,
        video.layer_updates,
        video.visible_updates,
        video.empty_updates,
        video.layer_errors,
        video.last_frame_width,
        video.last_frame_height,
        last_visible_layer,
    ));
    if let Some(diagnostics) = &sys.stats.wait_diagnostics {
        fields.push(format!("\"wait_diagnostics\": {}", diagnostics.json()));
    }
    if let Some(budget) = &sys.stats.frame_budget {
        fields.push(format!("\"frame_budget\": {}", budget.json()));
    }
    format!("{{\n  {}\n}}\n", fields.join(",\n  "))
}

/// Adapter for the same debugger protocol and snapshots as the built-in stack.
struct DebugSession<'a> {
    session: &'a Session,
    options: &'a Options,
    metrics: &'a Metrics,
    windowed: bool,
    started: Instant,
}

impl DebugTarget for DebugSession<'_> {
    type Backend = adv_runtime::Cpu;
    fn machine(&self) -> &adv_machine::Machine<Self::Backend> {
        &self.session.machine
    }
    fn guest_place(&self, address: u32) -> String {
        self.session.guest_place(address)
    }
    fn modules_report(&self) -> String {
        self.session.modules_report()
    }
    fn image_ranges(&self) -> Result<Vec<(u32, u32)>, String> {
        Ok(self
            .session
            .debug_modules()?
            .iter()
            .map(|m| (m.base, m.size))
            .collect())
    }
    fn profile_process_known(&self) -> bool {
        false
    }
    fn profile_place(&self, address: u32) -> String {
        format!("{address:#010x} (sample process unavailable)")
    }
    fn debug_counters(&self) -> [u64; 8] {
        self.session.debug_counters()
    }
    fn calls_report(&self, count: usize) -> String {
        format!(
            "pid {:#x}: NT/Unix and host-module calls (Wine PE calls are not traced)\n{}",
            self.session.machine.sys.pid,
            self.session.machine.sys.recent_calls_tail(count).join("\n")
        )
    }
    fn contexts_report(&self) -> String {
        self.session.contexts_report()
    }
    fn api_gaps_report(&self) -> String {
        self.session.sync_api_diagnostics();
        let gaps = self.session.stub_gaps.borrow();
        if gaps.called.is_empty() {
            "no called API gaps".into()
        } else {
            gaps.called.iter().cloned().collect::<Vec<_>>().join("\n")
        }
    }
    fn report(&self) -> String {
        report(
            self.options,
            self.session,
            self.metrics,
            self.windowed,
            self.started,
            None,
        )
    }
}

/// Run the guest and answer the host until it exits, the time limit passes
/// or a closed window's grace ends. Returns the exit code.
const STATUS_DLL_NOT_FOUND: u32 = 0xc000_0135;
/// The launch error naming a module the program needs that the Wine
/// installation does not provide; the launcher words it for the player.
const MISSING_DLL: &str = "missing_dll:";
/// How many frames a launcher may still present after it could not start its
/// 64-bit game (PROC-CREATE-6): an error box, but no play.
const LAUNCHER_FRAMES: u64 = 300;

fn drive(
    options: &Options,
    mut session: Session,
    mut worker: Option<frontend::Worker>,
    keys: &Arc<KeyState>,
    wake: &WakeEvent,
    mut debugger: Option<super::debug::Debugger>,
    started: Instant,
) -> Result<(u8, Session, adv_report::RunSummary), RunError> {
    let mut metrics = Metrics::new(super::audio::AudioOutput::from_stream(
        options.audio,
        worker.is_none(),
        session.audio_stream(),
    ));
    // The guest produces the next interactive frame on this thread, in
    // headless runs too (HOST-SES-13).
    #[cfg_attr(
        not(any(target_vendor = "apple", target_os = "android")),
        allow(unused_variables)
    )]
    let execution_thread = adv_sync::interactive::enter(adv_sync::interactive::Role::Execution);
    #[cfg(target_os = "android")]
    let perf_hint = Arc::new(super::performance_hint::PerformanceHint::start());
    #[cfg(target_os = "android")]
    let hint_active = perf_hint.is_active();
    #[cfg(target_os = "android")]
    {
        if hint_active {
            let observer = perf_hint.clone();
            session
                .machine
                .sys
                .set_frame_observer(Some(Arc::new(move |work| {
                    observer.on_frame(Instant::now(), work);
                })));
        }
        metrics.performance.execution_scheduling = Some(super::execution_scheduling(
            execution_thread.applied(),
            hint_active,
            perf_hint.thread_count(),
        ));
    }
    #[cfg(target_vendor = "apple")]
    {
        metrics.performance.execution_scheduling =
            Some(super::execution_scheduling(execution_thread.applied()));
    }
    metrics.since = started;
    let mut control = options
        .control_stdin
        .then(|| control::Control::start(wake.clone(), keys.clone()))
        .transpose()
        .map_err(|e| RunError::from_message(e, started.elapsed()))?;
    let mut recorder = Recorder::open(options.record_input.as_deref(), started)
        .map_err(|e| RunError::from_message(e, started.elapsed()))?;
    let mut subtitles = super::subtitles::Subtitles::default();
    let mut text_log = super::text_log::TextLog::open(options.text_log.as_deref())
        .map_err(|e| RunError::from_message(e, started.elapsed()))?;
    if text_log.is_some() {
        session.set_text_records(true);
    }
    if let Some(path) = &options.text_probes {
        let probes = super::text_probes::read(path)
            .map_err(|e| RunError::from_message(e, started.elapsed()))?;
        // The log records the bindings, now and when images change.
        session.set_text_probes(probes);
    }
    let auto_delay = options
        .auto_dialog_ms
        .map(|ms| Duration::from_millis(u64::from(ms)));
    let mut auto = AutoDialog::default();
    let native = worker.is_some() || control.is_some() || auto_delay.is_some();
    let mut close_at: Option<Instant> = None;
    let mut minimized = false;
    let mut suspension = super::Suspension::default();
    let mut user_closed = false;
    let mut user_force_closed = false;
    let mut dialogs_seen = std::collections::HashSet::<u32>::new();
    let mut sequencer = InputSequencer::default();
    let dispatch = |session: &mut Session, input: SequencedInput| -> Result<bool, String> {
        if matches!(input.message, 0x201..=0x208) {
            frontend::update_keys(keys, input.message, input.wparam, input.lparam);
        }
        let queued = session.input_at_queued(
            input.target.as_runtime(),
            input.message,
            input.wparam,
            input.lparam,
        )?;
        #[cfg(target_os = "android")]
        if queued && hint_active {
            perf_hint.on_input(Instant::now(), InputSequencer::is_mouse_move(input.message));
        }
        Ok(queued)
    };
    let mut outcome = Outcome {
        reason: "host_window_closed",
        ..Default::default()
    };
    let session_code_index = session_code_index_handle(&session);
    let result = (|| -> Result<(), String> {
        'run: loop {
            wake.clear_frontend();
            if let Some(worker) = worker.as_ref().filter(|w| w.stopped()) {
                // A force close from the UI ends the run as the window
                // event does; any other stop leaves the guest stranded.
                if worker.force_closed() {
                    user_force_closed = true;
                    break 'run;
                }
                return Err("UI stopped while the guest was running".into());
            }
            sequencer.advance(
                GuestProgress {
                    now: Instant::now(),
                    move_pending: session.mouse_move_pending(),
                    button_pending: session.mouse_button_pending(),
                    presented_frames: session.presented_frames(),
                    idle_waits: session.control_metrics().idle_waits,
                },
                |input| dispatch(&mut session, input),
            )?;
            while let Some(event) = worker
                .as_mut()
                .and_then(|worker| worker.next_input(&mut metrics.performance))
            {
                match event {
                    window::Event::Input {
                        message,
                        wparam,
                        lparam,
                    } => {
                        if let Some(debugger) = debugger.as_mut()
                            && super::debug_hotkey(keys, message, wparam)
                        {
                            debugger.hotkey(&DebugSession {
                                session: &session,
                                options,
                                metrics: &metrics,
                                windowed: worker.is_some(),
                                started,
                            });
                            continue;
                        }
                        Recorder::record(
                            &mut recorder,
                            format_args!("input {message:#x} {wparam:#x} {lparam:#x}"),
                        );
                        sequencer.push(
                            SequencedInput {
                                target: PointerTarget::Frame,
                                message,
                                wparam,
                                lparam,
                            },
                            Instant::now(),
                            |input| dispatch(&mut session, input),
                        )?;
                    }
                    window::Event::WindowInput {
                        window,
                        message,
                        wparam,
                        lparam,
                    } => {
                        Recorder::record(
                            &mut recorder,
                            format_args!(
                                "window-input {window:#x} {message:#x} {wparam:#x} {lparam:#x}"
                            ),
                        );
                        sequencer.push(
                            SequencedInput {
                                target: PointerTarget::Window(window),
                                message,
                                wparam,
                                lparam,
                            },
                            Instant::now(),
                            |input| dispatch(&mut session, input),
                        )?;
                    }

                    window::Event::Text(text, reply) => {
                        Recorder::record(&mut recorder, format_args!("text {text}"));
                        let _ = reply.send(session.text(&text));
                    }
                    window::Event::Close => {
                        user_closed = true;
                        Recorder::record(&mut recorder, format_args!("close"));
                        suspension.apply(&mut metrics.audio, None, Some(false), |paused| {
                            session.set_suspended(paused);
                        });
                        session.close();
                    }

                    window::Event::ForceClose => {
                        user_force_closed = true;
                        break 'run;
                    }

                    window::Event::AudioSuspended(sleeping) => {
                        suspension.apply(&mut metrics.audio, Some(sleeping), None, |paused| {
                            session.set_suspended(paused);
                        });
                    }

                    window::Event::Paused(value) => {
                        if value {
                            sequencer.reset();
                            keys.release_all();
                        }
                        suspension.apply(&mut metrics.audio, None, Some(value), |paused| {
                            session.set_suspended(paused);
                        });
                    }

                    window::Event::Subtitles(sink) => {
                        subtitles.subscribe(&mut session, sink, options.codepage.unwrap_or(932));
                    }
                    window::Event::SubtitleDelay(ms) => {
                        subtitles.hook_delay = Some(Duration::from_millis(ms.into()));
                    }
                    window::Event::TextHook(code, reply) => {
                        let _ = reply.send(subtitles.set_hook(
                            &mut session,
                            &code,
                            options.codepage.unwrap_or(932),
                        ));
                    }
                    window::Event::Volume(percent) => {
                        metrics.audio.set_volume(percent);
                    }
                    window::Event::AudioDuck(ducked) => {
                        metrics.audio.set_ducked(ducked);
                    }
                    window::Event::Disc(letter, image, reply) => {
                        let _ = reply.send(session.change_disc(letter, &image));
                    }
                    window::Event::ReportSnapshot(reply) => {
                        let snapshot = build_run_summary(
                            options,
                            &session,
                            &metrics,
                            None,
                            None,
                            false,
                            false,
                            true,
                            dialogs_seen.len() as u32,
                            session.milestones.elapsed_ms(),
                            worker.is_none(),
                        );
                        let _ = reply.send(snapshot);
                    }
                    window::Event::Screenshot(path, reply) => {
                        let saved = session
                            .capture()
                            .and_then(|()| super::save_frame(&path, session.frame()));
                        let _ = reply.send(saved);
                    }
                    window::Event::SaveSnapshot(reply) => {
                        let _ = reply.send(session.clone_save_journal());
                    }
                    window::Event::Repaint => {}
                    window::Event::FocusLost => {
                        sequencer.reset();
                        keys.release_all();
                        session.release_input();
                    }
                    window::Event::Menu(event) => {
                        session.menu_event(event);
                    }
                    #[cfg(target_os = "macos")]
                    window::Event::PopupMouseButtons { window, pressed } => {
                        session.release_mouse_buttons(window, pressed)?;
                        for key in [1, 2, 4] {
                            if pressed & key == 0 && keys.get(key) != 0 {
                                keys.set(key, false);
                            }
                        }
                    }
                    window::Event::Dialog(event) => {
                        session.dialog_event(event);
                    }
                }
            }
            if native {
                session.refresh_ui();
            }
            if let Some(controller) = control.as_mut() {
                let commands = if metrics.gate.frozen() {
                    controller.drain_frozen(true)
                } else {
                    controller.drain()
                };
                for command in commands {
                    if let control::Command::AwaitFrame(spec) = command {
                        let presented = session.presented_frames();
                        arm_gate(
                            &mut metrics.gate,
                            spec,
                            &mut session,
                            keys,
                            options.headless,
                            presented,
                        );
                        continue;
                    }
                    let close = matches!(command, control::Command::Close);
                    let result = match command {
                        control::Command::Resume => {
                            metrics.gate.resume(Instant::now()).map(|_| "resume".into())
                        }
                        control::Command::Report(path) => {
                            session.capture()?;
                            let snapshot = report(
                                options,
                                &session,
                                &metrics,
                                worker.is_some(),
                                started,
                                None,
                            );
                            super::write_report(&path, &snapshot, &session.machine.cpu)
                                .map(|_| format!("report {}", path.display()))
                        }
                        control::Command::ResetMetrics => {
                            session.reset_metrics();
                            let serial = session.presented_frames();
                            metrics.performance.reset(serial);
                            metrics.start_frame = serial;
                            metrics.since = Instant::now();
                            metrics.first_frame_seconds = None;
                            Ok(format!("reset-metrics start_frame={serial}"))
                        }
                        control::Command::Capture(path) => session
                            .capture()
                            .and_then(|()| save_frame(&path, session.frame()))
                            .map(|_| format!("capture {}", path.display())),
                        control::Command::Memory(address, len) => {
                            session.inspect_memory(address, len).map(|bytes| {
                                let hex = bytes
                                    .iter()
                                    .map(|byte| format!("{byte:02x}"))
                                    .collect::<String>();
                                format!("memory {address:#010x} {hex}")
                            })
                        }
                        command => {
                            let frames = session.presented_frames();
                            answer(&mut session, command, frames)
                        }
                    };
                    if close
                        && let Some(completion) = metrics
                            .gate
                            .close(session.presented_frames(), Instant::now())
                    {
                        complete_gate(completion, &mut session, keys);
                    }
                    control::acknowledge(result);
                    if close {
                        suspension.apply(&mut metrics.audio, None, Some(false), |paused| {
                            session.set_suspended(paused);
                        });
                        close_at.get_or_insert_with(Instant::now);
                        if let Some(worker) = worker.as_mut() {
                            worker.hide();
                        }
                    }
                }
            }
            if let Some(delay) = auto_delay {
                auto.answer(delay, &mut session, Instant::now());
            }
            if let Some(completion) = observe_gate(&mut session, &mut metrics)? {
                complete_gate(completion, &mut session, keys);
            }
            let reason = if options
                .frames
                .is_some_and(|frames| session.presented_frames() >= frames)
            {
                Some("frame_limit")
            } else if options
                .seconds
                .is_some_and(|seconds| started.elapsed().as_secs_f64() >= seconds)
            {
                Some("time_limit")
            } else if close_at.is_some_and(|at| at.elapsed() >= CLOSE_GRACE) {
                Some("host_window_closed")
            } else {
                None
            };
            if let Some(reason) = reason {
                outcome.reason = reason;
                break;
            }
            if let Some(debugger) = debugger.as_mut() {
                debugger.suspension(&suspension, metrics.gate.frozen());
                debugger.serve(&DebugSession {
                    session: &session,
                    options,
                    metrics: &metrics,
                    windowed: worker.is_some(),
                    started,
                });
            }
            if suspension.paused || metrics.gate.frozen() {
                #[cfg(target_os = "android")]
                perf_hint.set_paused(true);
                if metrics.gate.frozen() {
                    metrics.audio.set_suspended(true);
                }
                if !control.as_ref().is_some_and(control::Control::has_pending) {
                    let wait = if metrics.gate.frozen() {
                        let limit = options.seconds.map(|seconds| {
                            Duration::from_secs_f64(seconds).saturating_sub(started.elapsed())
                        });
                        let closing = close_at.map(|at| CLOSE_GRACE.saturating_sub(at.elapsed()));
                        match (limit, closing) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (a, b) => a.or(b),
                        }
                    } else {
                        None
                    };
                    wake.wait(wait).map_err(|e| e.to_string())?;
                }
                continue;
            }
            #[cfg(target_os = "android")]
            {
                perf_hint.set_paused(false);
                if perf_hint.refresh_threads() {
                    metrics.performance.execution_scheduling = Some(super::execution_scheduling(
                        execution_thread.applied(),
                        hint_active,
                        perf_hint.thread_count(),
                    ));
                }
            }
            metrics.audio.set_suspended(suspension.sleeping);
            metrics.audio.update();
            let run_before = session.control_metrics().run_time;
            let now = Instant::now();
            let base_slice = if auto_delay.is_some() {
                SLICE
            } else if worker.is_some() {
                WINDOWED_SLICE
            } else {
                HEADLESS_SLICE
            };
            let mut slice = metrics
                .gate
                .remaining(now)
                .unwrap_or(base_slice)
                .min(base_slice);
            if let Some(seconds) = options.seconds {
                slice =
                    slice.min(Duration::from_secs_f64(seconds).saturating_sub(started.elapsed()));
            }
            if let Some(at) = close_at {
                slice = slice.min(CLOSE_GRACE.saturating_sub(at.elapsed()));
            }
            if let Some(wait) = sequencer.next_wait(now) {
                slice = slice.min(wait);
            }
            let deadline = subtitles.deadline(now + slice);
            let stop =
                if metrics.gate.pending() || options.frames.is_some() || sequencer.has_pending() {
                    session.run_ui(deadline)
                } else {
                    session.run(deadline)
                };
            observe_session_code_index(&session, session_code_index.as_ref());
            #[cfg(target_os = "android")]
            if hint_active && matches!(stop, Stop::Paused) {
                let now = Instant::now();
                perf_hint.on_step(now, session.machine.sys.current_frame_active_ns(now));
            }
            if let Some(controller) = control.as_mut() {
                controller.after_guest_step(!wake.frontend_pending());
            }
            let serial = session.presented_frames();
            if let Some(debugger) = debugger.as_mut() {
                debugger.after_step(
                    session.control_metrics().run_time - run_before,
                    serial,
                    &DebugSession {
                        session: &session,
                        options,
                        metrics: &metrics,
                        windowed: worker.is_some(),
                        started,
                    },
                );
            }
            let step_active = session.control_metrics().run_time - run_before;
            metrics.performance.step(step_active, serial);
            if serial > metrics.start_frame && metrics.first_frame_seconds.is_none() {
                metrics.first_frame_seconds = Some(metrics.since.elapsed().as_secs_f64());
            }
            if let Some(completion) = observe_gate(&mut session, &mut metrics)? {
                complete_gate(completion, &mut session, keys);
            }
            match stop {
                Stop::Paused => {}
                Stop::Exited(code) => {
                    outcome.reason = "guest_exit";
                    outcome.exit_code = Some(code);
                    break;
                }
                Stop::Failed(error) => return Err(error),
            }
            subtitles.update(&mut session, serial, keys);
            if text_log.is_some() {
                super::text_log::TextLog::write(
                    &mut text_log,
                    session.take_text_records(),
                    session.window_planes(),
                );
            }
            for url in session.take_links() {
                match worker.as_mut() {
                    Some(worker) => worker.open_link(url),
                    None => eprintln!("wine: open {url}"),
                }
            }
            if let Some(worker) = worker.as_mut() {
                let bar = session.menu_bar();
                if worker.needs_menu(bar.key) {
                    worker.publish_menu(bar);
                }
                let dialogs = session.dialogs();
                for dialog in &dialogs.dialogs {
                    dialogs_seen.insert(dialog.target.hwnd);
                }
                worker.publish_dialogs(dialogs);
                // A guest minimizing itself (a boss key) minimizes the host
                // window; restoring that window restores the guest.
                let now_minimized = session.minimized();
                if now_minimized && !minimized {
                    worker.minimize();
                }
                minimized = now_minimized;
            }
        }
        Ok(())
    })();
    #[cfg(target_os = "android")]
    session.machine.sys.set_frame_observer(None);
    let ended = session.milestones.elapsed_ms();
    if let Err(error) = result {
        outcome.reason = "guest_failure";
        outcome.failure = Some(error);
    }
    if let Some(completion) = metrics.gate.abort(
        "guest stopped before target",
        session.presented_frames(),
        Instant::now(),
    ) {
        complete_gate(completion, &mut session, keys);
    }
    if text_log.is_some() {
        super::text_log::TextLog::write(
            &mut text_log,
            session.take_text_records(),
            session.window_planes(),
        );
    }
    // A game may start an optional 64-bit helper, such as a crash handler, and
    // play on; a launcher stops soon after its game could not start.
    let missing_layer = outcome.failure.is_none()
        && !user_force_closed
        && session
            .frames_since_refused_child()
            .is_some_and(|frames| frames < LAUNCHER_FRAMES);
    if missing_layer {
        outcome.failure = Some(crate::arch::wide_child_error());
    }
    session.machine.sys.trace.flush();
    session
        .machine
        .sys
        .schedule_trace
        .flush()
        .map_err(|e| RunError::from_message(e.to_string(), started.elapsed()))?;
    if let Err(error) = session.machine.cpu.persist() {
        eprintln!("warning: {error}");
    }
    finalize_session_code_index(&mut session, session_code_index.as_ref());
    if needs_exit_capture(options, session.presented_frames()) {
        outcome.screenshot_error = session.capture().err();
    }
    if outcome.screenshot_error.is_none() {
        outcome.screenshot_error = options
            .screenshot
            .as_ref()
            .and_then(|path| save_frame(path, session.frame()).err());
    }
    if let Some(path) = &options.report {
        let snapshot = report(
            options,
            &session,
            &metrics,
            worker.is_some(),
            started,
            Some(&outcome),
        );
        super::write_report(path, &snapshot, &session.machine.cpu)
            .map_err(|e| RunError::from_message(e, started.elapsed()))?;
    }
    options
        .write_profiles(&session.machine)
        .map_err(|e| RunError::from_message(e, started.elapsed()))?;
    if let Some(error) = &outcome.failure {
        eprintln!("wine: {error}");
    }
    let code = if outcome.failure.is_some() {
        1
    } else {
        outcome.exit_code.unwrap_or(0) as u8
    };
    let missing_dll = if outcome.exit_code == Some(STATUS_DLL_NOT_FOUND) {
        session.missing_import()
    } else if !user_closed
        && !user_force_closed
        && metrics.performance.run_frames == 0
        && outcome.failure.is_none()
        && outcome.exit_code.is_some_and(|code| code != 0)
        && session.missing_dotnet_runtime(outcome.exit_code)
    {
        Some("mscoree.dll".to_owned())
    } else {
        None
    };
    let summary = build_run_summary(
        options,
        &session,
        &metrics,
        Some(&outcome),
        missing_dll.as_deref(),
        user_closed,
        user_force_closed,
        false,
        dialogs_seen.len() as u32,
        ended,
        worker.is_none(),
    );
    if let Some(error) = outcome.screenshot_error {
        let saves = session.save_snapshot();
        return Err(RunError::new(error, summary).with_saves(saves));
    }
    if let Some(module) = missing_dll {
        let saves = session.save_snapshot();
        return Err(RunError::new(format!("{MISSING_DLL}{module}"), summary).with_saves(saves));
    }
    if missing_layer && let Some(error) = outcome.failure {
        let saves = session.save_snapshot();
        return Err(RunError::new(error, summary).with_saves(saves));
    }
    Ok((code, session, summary))
}

#[allow(clippy::too_many_arguments)]
fn build_run_summary(
    options: &Options,
    session: &Session,
    metrics: &Metrics,
    outcome: Option<&Outcome>,
    missing_dll: Option<&str>,
    user_closed: bool,
    user_force_closed: bool,
    is_live_snapshot: bool,
    dialogs_shown: u32,
    ended: u64,
    headless: bool,
) -> adv_report::RunSummary {
    session.sync_api_diagnostics();
    let process = session.failed_process.unwrap_or(session.machine.sys.pid);
    let mut crash = None;
    let mut failure = None;
    if let Some(outcome) = outcome {
        session.debug_processes(|machine| {
            if machine.sys.pid == process {
                failure = super::report_machine_failure(
                    machine,
                    outcome.failure.as_deref(),
                    outcome.exit_code,
                    missing_dll,
                    &session.stub_gaps.borrow(),
                    Duration::from_millis(ended),
                );
                // Never infer a crash from a nonzero exit, loss of the host, or
                // a previous first-chance fault that the guest may have handled.
                if options.program.is_none()
                    && !user_closed
                    && !user_force_closed
                    && !is_live_snapshot
                {
                    use adv_report::CrashOrigin;
                    use adv_runtime::wine::session::{Postmortem, Record};
                    if machine.ext.try_get::<Postmortem>().is_some() {
                        crash = Some(CrashOrigin::Winedbg);
                    } else if process == session.main_process
                        && (machine.ext.try_get::<Record>().is_some()
                            || outcome
                                .failure
                                .as_deref()
                                .is_some_and(|s| s.contains("unhandled CPU")))
                    {
                        crash = Some(CrashOrigin::Main);
                    }
                }
            }
        });
    }
    let stop = if is_live_snapshot {
        adv_report::StopReason::LiveSnapshot
    } else if user_force_closed {
        adv_report::StopReason::UserForceClose
    } else if failure
        .as_ref()
        .is_some_and(|f| f.kind == adv_report::FailureKind::HostPanic)
    {
        adv_report::StopReason::Panic
    } else if outcome.is_some_and(|o| o.failure.is_some()) {
        if failure
            .as_ref()
            .is_some_and(|f| f.kind == adv_report::FailureKind::HostError)
        {
            adv_report::StopReason::HostError
        } else {
            adv_report::StopReason::GuestFailure
        }
    } else if user_closed || outcome.is_some_and(|o| o.reason == "host_window_closed") {
        adv_report::StopReason::UserClose
    } else {
        adv_report::StopReason::GuestExit
    };
    let present_size = {
        let frame = session.frame();
        (frame.width > 0 && frame.height > 0).then_some([frame.width, frame.height])
    };
    let last_frame = metrics
        .performance
        .run_last_frame
        .map(|at| at.duration_since(session.milestones.started).as_millis() as u64);
    let frames = metrics.performance.run_frames;
    let should_capture_hang = is_live_snapshot
        || crash.is_some()
        || user_force_closed
        || (frames == 0 && ended >= 5_000)
        || last_frame.is_some_and(|lf| ended.saturating_sub(lf) >= 5_000);
    let hang = should_capture_hang.then(|| {
        let control = session.control_metrics();
        let total = control.run_time + control.wait_time;
        let idle_wait_pct = (!total.is_zero())
            .then(|| ((control.wait_time.as_secs_f64() / total.as_secs_f64()) * 100.0).round())
            .map(|pct| pct.clamp(0.0, 100.0) as u8);
        let threads = session
            .collect_thread_snapshots(adv_report::MAX_HANG_THREADS)
            .into_iter()
            .map(|t| adv_report::ThreadSnapshot {
                tid: t.tid,
                state: t.state.to_owned(),
                blocked_api: t
                    .blocked_api
                    .filter(|api| adv_report::api_name(api) || adv_report::is_safe_token(api, 96)),
                stack: t
                    .stack
                    .into_iter()
                    .take(6)
                    .map(|addr| super::anonymize_site(&session.machine, addr))
                    .collect(),
            })
            .collect();
        let top_boundaries = session
            .boundaries()
            .top_entries(adv_report::MAX_HANG_BOUNDARIES)
            .into_iter()
            .filter(|(_, name, _, _)| adv_report::is_safe_token(name, 96))
            .map(|(kind, name, calls, host_ms)| adv_report::BoundaryStat {
                kind: kind.to_owned(),
                name,
                calls,
                host_ms,
            })
            .collect();
        adv_report::HangSnapshot {
            exec_thread_responsive: true,
            idle_wait_pct,
            threads,
            top_boundaries,
        }
    });

    let raw = session.collect_diagnostics_raw();
    let warnings: Vec<_> = raw
        .warnings
        .into_iter()
        .filter_map(|(api, reason, count)| {
            let api_ok = adv_report::api_name(&api) || adv_report::is_safe_token(&api, 96);
            let reason = super::sanitize_diag_reason(&reason, 140)?;
            api_ok.then_some(adv_report::WarningStat { api, reason, count })
        })
        .take(adv_report::MAX_DIAG_ENTRIES)
        .collect();
    let rejected_probes: Vec<_> = raw
        .rejected_probes
        .into_iter()
        .filter_map(|(api, detail, count)| {
            let api_ok = adv_report::api_name(&api) || adv_report::is_safe_token(&api, 96);
            let detail = super::sanitize_diag_reason(&detail, 120)?;
            api_ok.then_some(adv_report::ProbeRejection { api, detail, count })
        })
        .take(adv_report::MAX_PROBE_ENTRIES)
        .collect();
    let wine_errors: Vec<_> = raw
        .wine_errors
        .into_iter()
        .filter(|(level, channel, func, _)| {
            matches!(level.as_str(), "err" | "fixme")
                && adv_report::is_safe_token(channel, 32)
                && adv_report::is_safe_token(func, 64)
        })
        .take(adv_report::MAX_DIAG_ENTRIES)
        .map(|(level, channel, func, count)| adv_report::WineLogStat {
            level,
            channel,
            func,
            count,
        })
        .collect();
    let hooked_exports: Vec<_> = raw
        .hooked_exports
        .into_iter()
        .filter(|(api, form)| adv_report::api_name(api) && adv_report::is_safe_token(form, 32))
        .take(adv_report::MAX_DIAG_ENTRIES)
        .map(|(api, form)| adv_report::HookedExport {
            api,
            form: form.to_owned(),
        })
        .collect();
    let exceptions_seen: Vec<_> = raw
        .exceptions_seen
        .into_iter()
        .take(adv_report::MAX_PROBE_ENTRIES)
        .map(|(code, count, last_pc)| adv_report::ExceptionStat {
            code: format!("{code:#010x}"),
            count,
            last_pc: (last_pc != 0).then(|| super::anonymize_site(&session.machine, last_pc)),
        })
        .collect();
    #[cfg(feature = "gpu")]
    let (d3d9_draws, d3d9_readback_kb) = adv_runtime::d3d9_counters(&session.machine.ext)
        .map_or((0, 0), |c| (c.gpu_draws, c.readback_bytes / 1024));
    #[cfg(not(feature = "gpu"))]
    let (d3d9_draws, d3d9_readback_kb) = (0u64, 0u64);
    let graphics_diag = (!raw.graphics_fronts.is_empty() || d3d9_draws > 0 || d3d9_readback_kb > 0)
        .then(|| adv_report::GraphicsDiag {
            fronts: raw
                .graphics_fronts
                .into_iter()
                .take(8)
                .map(str::to_owned)
                .collect(),
            d3d9_draws,
            d3d9_readback_kb,
        });
    let dsound_failures: std::collections::BTreeMap<String, u64> = session
        .directsound_create_failures()
        .into_iter()
        .filter(|(k, _)| adv_report::is_safe_token(k, 64))
        .take(adv_report::MAX_PROBE_ENTRIES)
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
    let audio_video_diag = (!raw.audio_fronts.is_empty()
        || !raw.video_fronts.is_empty()
        || !dsound_failures.is_empty())
    .then(|| adv_report::AudioVideoDiag {
        audio_fronts: raw
            .audio_fronts
            .into_iter()
            .take(8)
            .map(str::to_owned)
            .collect(),
        video_fronts: raw
            .video_fronts
            .into_iter()
            .take(8)
            .map(str::to_owned)
            .collect(),
        dsound_create_failures: dsound_failures,
    });
    let mut missing_standard: Vec<String> = raw
        .font_events
        .missing_faces
        .iter()
        .filter_map(|face| adv_report::canonical_standard_font(face).map(str::to_owned))
        .collect();
    missing_standard.sort();
    missing_standard.dedup();
    missing_standard.truncate(adv_report::MAX_PROBE_ENTRIES);
    let font_diag = (!missing_standard.is_empty()
        || raw.font_events.substitutions > 0
        || !raw.font_events.charsets.is_empty()
        || !raw.font_events.gdi_codepages.is_empty())
    .then(|| adv_report::FontDiag {
        missing_standard,
        substitutions: raw.font_events.substitutions,
        charsets: raw
            .font_events
            .charsets
            .into_iter()
            .take(adv_report::MAX_PROBE_ENTRIES)
            .collect(),
        gdi_codepages: raw.font_events.gdi_codepages.into_iter().take(8).collect(),
    });
    let (top_level, visible, live_dialogs) = raw.windows;
    let windows_diag =
        (top_level > 0 || visible > 0 || live_dialogs > 0).then_some(adv_report::WindowDiag {
            top_level,
            visible,
            dialogs: live_dialogs,
        });
    let host_panics = if failure
        .as_ref()
        .is_some_and(|f| f.kind == adv_report::FailureKind::HostPanic)
    {
        Vec::new()
    } else {
        super::panic_report::session_panics()
    };
    let diagnostics = adv_report::Diagnostics {
        warnings,
        rejected_probes,
        wine_errors,
        hooked_exports,
        exceptions_seen,
        graphics: graphics_diag,
        audio_video: audio_video_diag,
        fonts: font_diag,
        windows: windows_diag,
        host_panics,
    };
    let diagnostics = (!diagnostics.is_empty()).then_some(diagnostics);

    let mut perf = adv_report::Perf::from_samples(metrics.performance.frame_samples());
    if let Some(perf) = &mut perf {
        let counters = session.debug_counters();
        let forms = &counters[3..8];
        let total: u64 = forms.iter().sum();
        if total > 0 {
            let pct = |n: u64| {
                ((n as f64 / total as f64) * 100.0)
                    .round()
                    .clamp(0.0, 100.0) as u8
            };
            perf.cpu_share = Some(adv_report::CpuShare {
                translated_pct: pct(forms[0]),
                apply_pct: pct(forms[1]),
                interpret_pct: pct(forms[2]),
                interpreter_pct: pct(forms[3]),
                rep_pct: pct(forms[4]),
            });
        }
        perf.top_cliffs = raw
            .top_cliffs
            .into_iter()
            .filter_map(|(name, count)| {
                let name = super::sanitize_diag_reason(&name, 64)?;
                Some(adv_report::CliffStat { name, count })
            })
            .take(adv_report::MAX_CLIFF_ENTRIES)
            .collect();
        perf.peak_heap_mb = crate::heap::usage().map(|(_, peak)| (peak / (1024 * 1024)) as u32);
    }

    let adapter = session
        .machine
        .ext
        .get::<adv_device::surface::SurfaceStore>()
        .device()
        .adapter_identity();
    adv_report::RunSummary {
        run: Some(adv_report::RunInfo {
            jit: options.jit,
            stop,
            exit_code: outcome.and_then(|o| o.exit_code).map(|c| format!("{c:#x}")),
            processes: session.processes_spawned,
            failed_is_child: failure.is_some() && process != session.main_process,
            crash,
            dialogs_shown,
            present_size,
        }),
        failure,
        hang,
        diagnostics,
        graphics: Some(adv_report::Graphics {
            api: if adapter.api == "metal" {
                adv_report::GraphicsApi::Metal
            } else {
                adv_report::GraphicsApi::Vulkan
            },
            name: adapter.name,
            vendor: adapter.vendor,
            device: adapter.device,
            driver: adapter.driver,
            tier: adapter.tier,
        }),
        settings: headless.then(|| super::report_settings(options, None, None)),
        api_gaps: adv_report::ApiGaps::new(session.stub_gaps.borrow().called.iter().cloned(), []),
        perf,
        timeline: Some(adv_report::Timeline {
            window: session.milestones.window.get().copied(),
            frame: metrics
                .performance
                .run_first_frame
                .map(|at| at.duration_since(session.milestones.started).as_millis() as u64),
            audio: session.milestones.audio.get().copied(),
            video: session.milestones.video.get().copied(),
            input: session.milestones.input.get().copied(),
            frames,
            last_frame,
            end: ended,
        }),
    }
}

/// Only read back the latest GPU frame on exit when a consumer actually uses
/// its pixels (screenshot file or JSON report checksum/dimensions).
fn needs_exit_capture(options: &Options, presented_frames: u64) -> bool {
    presented_frames > 0 && (options.screenshot.is_some() || options.report.is_some())
}

fn position(x: i16, y: i16) -> u32 {
    u32::from(x as u16) | u32::from(y as u16) << 16
}

// Both widths route these operations to the family's foreground process.
macro_rules! controls {
    ($(fn $name:ident(&mut self $(, $arg:ident: $ty:ty)*) -> $ret:ty;)*) => {
        trait ControlSession {
            $(fn $name(&mut self $(, $arg: $ty)*) -> $ret;)*
        }
        impl ControlSession for Session {
            $(fn $name(&mut self $(, $arg: $ty)*) -> $ret { Session::$name(self $(, $arg)*) })*
        }
        impl ControlSession for Session64 {
            $(fn $name(&mut self $(, $arg: $ty)*) -> $ret { Session64::$name(self $(, $arg)*) })*
        }
    };
}
controls! {
    fn input(&mut self, message: u32, wparam: u32, lparam: u32) -> Result<(), String>;
    fn input_at(&mut self, pointer: adv_runtime::Pointer, message: u32, wparam: u32, lparam: u32) -> Result<(), String>;
    fn text(&mut self, text: &str) -> usize;
    fn activate(&mut self, active: bool) -> bool;
    fn input_view(&mut self) -> adv_runtime::InputView;
    fn window_at(&mut self, x: i32, y: i32) -> Option<adv_runtime::WindowView>;
    fn dialogs(&mut self) -> DialogSet;
    fn dialog_event(&mut self, event: DialogEvent) -> bool;
    fn menu_bar(&mut self) -> adv_runtime::MenuBar;
    fn menu_event(&mut self, event: adv_runtime::MenuEvent) -> bool;
    fn close(&mut self) -> bool;
}

/// One control command against the session.
fn answer<S: ControlSession>(
    session: &mut S,
    command: control::Command,
    frames: u64,
) -> Result<String, String> {
    use control::Command;
    let targeted = |session: &mut S| session.input_view().top != 0;
    let post = |session: &mut S, message, wparam, lparam| {
        targeted(session) && session.input(message, wparam, lparam).is_ok()
    };
    match command {
        Command::Click(x, y) => {
            let at = position(x, y);
            let posted = [(0x200, 0), (0x201, 1), (0x202, 0)]
                .into_iter()
                .filter(|&(message, wparam)| post(session, message, wparam, at))
                .count();
            if posted == 3 {
                Ok(format!("click {x} {y}"))
            } else {
                Err("click has no guest target window".into())
            }
        }
        Command::MouseDown(x, y)
        | Command::MouseUp(x, y)
        | Command::RightMouseDown(x, y)
        | Command::RightMouseUp(x, y) => {
            let right = matches!(
                command,
                Command::RightMouseDown(..) | Command::RightMouseUp(..)
            );
            let pressed = matches!(
                command,
                Command::MouseDown(..) | Command::RightMouseDown(..)
            );
            let buttons = match (pressed, right) {
                (false, _) => 0,
                (true, false) => 1,
                (true, true) => 2,
            };
            let message = match (right, pressed) {
                (false, true) => 0x201,
                (false, false) => 0x202,
                (true, true) => 0x204,
                (true, false) => 0x205,
            };
            let at = position(x, y);
            if post(session, 0x200, buttons, at) && post(session, message, buttons, at) {
                Ok(format!(
                    "{}mouse-{} {x} {y}",
                    if right { "right-" } else { "" },
                    if pressed { "down" } else { "up" }
                ))
            } else {
                Err("mouse button has no guest target window".into())
            }
        }
        Command::Move(x, y) => {
            if post(session, 0x200, 0, position(x, y)) {
                Ok(format!("move {x} {y}"))
            } else {
                Err("mouse move has no guest target window".into())
            }
        }
        Command::Key(key) => {
            if post(session, 0x100, key, 1) && post(session, 0x101, key, 0xc000_0001) {
                Ok(format!("key {key}"))
            } else {
                Err("key has no guest target window".into())
            }
        }
        Command::KeyDown(key) | Command::KeyUp(key) => {
            let pressed = matches!(command, Command::KeyDown(_));
            let (message, lparam) = if pressed {
                (0x100, 1)
            } else {
                (0x101, 0xc000_0001)
            };
            if post(session, message, key, lparam) {
                Ok(format!("key-{} {key}", if pressed { "down" } else { "up" }))
            } else {
                Err("key has no guest target window".into())
            }
        }
        Command::Input(message, wparam, lparam) => session
            .input_at(adv_runtime::Pointer::Frame, message, wparam, lparam)
            .map(|()| format!("input {message:#x}")),
        Command::WindowInput(window, message, wparam, lparam) => session
            .input_at(
                adv_runtime::Pointer::Window(window),
                message,
                wparam,
                lparam,
            )
            .map(|()| format!("window-input {window:#x} {message:#x}")),
        Command::Text(text) => {
            let typed = session.text(&text);
            let total = text.chars().count();
            if typed == total {
                Ok(format!("text {typed}"))
            } else {
                Err(format!("text posted {typed} of {total} characters"))
            }
        }
        Command::Activate(active) => {
            if session.activate(active) {
                Ok(format!("activate {}", u8::from(active)))
            } else {
                Err("activation has no guest target window".into())
            }
        }
        Command::Windows => {
            let view = session.input_view();
            Ok(format!(
                "windows {{\"frames\": {}, \"top\": {}, \"focus\": {}, \"active\": {}, \"capture\": {}, \"windows\": [{}]}}",
                frames,
                view.top,
                view.focus,
                view.active,
                view.capture,
                view.windows
                    .iter()
                    .map(window_json)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
        Command::Hit(x, y) => Ok(format!(
            "hit {}",
            session
                .window_at(x.into(), y.into())
                .map_or_else(|| "null".into(), |window| window_json(&window))
        )),
        Command::Dialogs => Ok(format!(
            "dialogs {}",
            json(&format!("{:?}", session.dialogs()))
        )),
        Command::Dialog(id) | Command::DialogTrack(id, _) => {
            let set = session.dialogs();
            let found: Vec<_> = usable(&set)
                .flat_map(|dialog| dialog.controls.iter())
                .filter(|control| control.target.id == id && control.visible && control.enabled)
                .map(|control| control.target)
                .collect();
            let event = match command {
                Command::DialogTrack(_, value) => found.first().map(|&target| DialogEvent::Track {
                    target,
                    value,
                    code: 4,
                }),
                _ => found.first().map(|&target| DialogEvent::Click(target)),
            };
            match event {
                Some(event) if found.len() == 1 && session.dialog_event(event.clone()) => {
                    Ok(format!("dialog {id}"))
                }
                _ => Err(format!(
                    "dialog control {id} is missing, ambiguous or disabled"
                )),
            }
        }
        Command::DialogClose => {
            let set = session.dialogs();
            let found: Vec<_> = usable(&set).map(|dialog| dialog.target).collect();
            if found.len() == 1 && session.dialog_event(DialogEvent::Close(found[0])) {
                Ok("dialog-close".into())
            } else {
                Err("dialog-close requires one visible enabled dialog".into())
            }
        }
        Command::Menus => {
            fn visit(items: &[adv_runtime::MenuItem], path: &str, rows: &mut Vec<String>) {
                for item in items {
                    let label = format!("{path}/{}", String::from_utf16_lossy(&item.text));
                    if item.children.is_empty() {
                        rows.push(format!("{}:{}:{}", item.command.id, item.flags, label));
                    } else {
                        visit(&item.children, &label, rows);
                    }
                }
            }
            let bar = session.menu_bar();
            let mut rows = Vec::new();
            visit(&bar.items, "", &mut rows);
            Ok(format!(
                "menus enabled={} {}",
                bar.key.enabled,
                json(&rows.join(" | "))
            ))
        }
        Command::Menu(id) => {
            fn find(
                items: &[adv_runtime::MenuItem],
                id: u32,
                found: &mut Vec<adv_runtime::MenuCommand>,
            ) {
                for item in items {
                    if item.children.is_empty() && item.command.id == id {
                        found.push(item.command);
                    }
                    find(&item.children, id, found);
                }
            }
            let mut found = Vec::new();
            find(&session.menu_bar().items, id, &mut found);
            if found.len() == 1 && session.menu_event(adv_runtime::MenuEvent::Command(found[0])) {
                Ok(format!("menu {id}"))
            } else {
                Err(format!(
                    "menu {id} is missing, ambiguous, detached or disabled"
                ))
            }
        }
        Command::Close => {
            session.close();
            Ok("close".into())
        }
        Command::Error(error) => Err(error),
        Command::Capture(_)
        | Command::Memory(..)
        | Command::Report(_)
        | Command::ResetMetrics
        | Command::AwaitFrame(_)
        | Command::Resume => {
            unreachable!("run-loop command")
        }
    }
}

fn usable(set: &DialogSet) -> impl Iterator<Item = &adv_runtime::DialogWindow> {
    set.dialogs
        .iter()
        .filter(|dialog| dialog.visible && dialog.enabled)
}

#[cfg(test)]
mod exit_capture_tests {
    use super::{Options, needs_exit_capture};
    use std::path::PathBuf;

    #[test]
    fn exit_capture_runs_only_when_screenshot_or_report_needs_frame() {
        let mut options = Options::new(PathBuf::from("game.exe"), PathBuf::from("data"));
        // Normal launcher runs have neither --screenshot nor --report: zero GPU readback on exit.
        assert!(!needs_exit_capture(&options, 0));
        assert!(!needs_exit_capture(&options, 120));

        // --screenshot requires a capture once at least one frame has been presented.
        options.screenshot = Some(PathBuf::from("out.png"));
        assert!(!needs_exit_capture(&options, 0));
        assert!(needs_exit_capture(&options, 1));

        // --report reads frame dimensions and checksum, so it captures when frames were presented.
        options.screenshot = None;
        options.report = Some(PathBuf::from("report.json"));
        assert!(!needs_exit_capture(&options, 0));
        assert!(needs_exit_capture(&options, 5));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[allow(dead_code)]
    mod wine {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../adv-nt/tests/common/wine.rs"
        ));
    }
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    use std::process::{Command, Stdio};

    // spec: REPORT-GAP-1, REPORT-FAIL-1, REPORT-TIME-1, REPORT-SITE-1
    #[test]
    fn report_wine_stubs_locate_the_failure() {
        let _guard = crate::panic_report::test_guard();
        let wine::Wine { dist, probes } = wine::wine();
        let root = std::env::temp_dir().join(format!("adv-report-stub-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut environment = WineHost::default();
        for (probe, api) in [
            ("report_stub.exe", Some("advapi32.dll!CredProfileLoaded")),
            (
                "report_syscall_stub.exe",
                Some("ntdll!NtApphelpCacheControl"),
            ),
            ("report_child_fault.exe", None),
        ] {
            let exe = probes.join(probe);
            let mut options = Options::new(exe.clone(), root.join("data"));
            options.headless = true;
            options.codepage = Some(1252);
            options.wine_prefix = Some(root.join("prefix"));
            options.seconds = Some(20.0);
            let wake = WakeEvent::new().unwrap();
            let mut background = adv_sync::background::Builder::new(wake.clone()).unwrap();
            let sender = background
                .sender_with_capacity_wake(8, 8, wake.clone())
                .unwrap();
            let mut service = background.start().unwrap();
            let keys = Arc::new(KeyState::default());
            let host = Host {
                capture: None,
                background: sender.into_local(),
                gpu: None,
                pacer: None,
            };
            let session =
                start(&mut environment, &options, &dist, wake.clone(), &keys, host).unwrap();
            let (_, session, summary) =
                drive(&options, session, None, &keys, &wake, None, Instant::now()).unwrap();
            service.shutdown();
            let failure = summary.failure.as_ref().unwrap();
            if let Some(api) = api {
                let gaps = summary.api_gaps.as_ref().unwrap();
                let mut expected = vec!["example.dll!Missing", api];
                expected.sort_unstable();
                assert_eq!(gaps.called, expected);
                assert!(gaps.imported.is_empty());
                assert_eq!(failure.kind, adv_report::FailureKind::Api);
                assert_eq!(failure.api.as_deref(), Some(api));
                let metrics = Metrics::new(super::super::audio::AudioOutput::from_stream(
                    false,
                    true,
                    session.audio_stream(),
                ));
                let debug = DebugSession {
                    session: &session,
                    options: &options,
                    metrics: &metrics,
                    windowed: false,
                    started: Instant::now(),
                };
                assert_eq!(debug.api_gaps_report(), gaps.called.join("\n"));
            } else {
                assert_ne!(session.failed_process, Some(session.machine.sys.pid));
                assert_eq!(failure.kind, adv_report::FailureKind::Cpu);
                assert!(
                    failure
                        .cpu_fault
                        .as_ref()
                        .unwrap()
                        .starts_with("exception 0xc000001d at exe+0x"),
                    "{failure:?}"
                );
                assert!(summary.api_gaps.is_none());
            }
            assert_eq!(summary.timeline.as_ref().unwrap().frames, 0);
            let settings = summary.settings.as_ref().unwrap();
            assert_eq!(
                (settings.upscaler, settings.scaling, settings.fast_forward),
                (None, None, None)
            );
            let report = adv_report::Report {
                schema: adv_report::SCHEMA.into(),
                dedupe_key: adv_report::dedupe_key(
                    &[1; 32],
                    &adv_report::Game::identify(&exe, 1252).unwrap().exe_sha256,
                ),
                app: adv_report::App {
                    version: env!("CARGO_PKG_VERSION").into(),
                    build: env!("ADV_SHELL_BUILD").into(),
                    channel: "test".into(),
                },
                platform: adv_report::Platform::current(
                    summary.graphics.clone().unwrap(),
                    summary.settings.clone().unwrap(),
                ),
                game: adv_report::Game::identify(&exe, 1252).unwrap(),
                title: None,
                outcome: adv_report::Outcome::Failed,
                issues: vec![adv_report::Issue::Crash],
                perf_issues: None,
                note: None,
                run: summary.run,
                failure: summary.failure,
                hang: summary.hang,
                diagnostics: summary.diagnostics,
                perf: summary.perf,
                api_gaps: summary.api_gaps,
                timeline: summary.timeline,
            };
            let json = adv_report::to_json(&report).unwrap();
            println!("{json}");
        }
        drop(environment);
        std::fs::remove_dir_all(root).unwrap();
    }

    // spec: WINE-UI-5, WINE-SES-7
    #[test]
    #[ignore = "subprocess entry for execution limit reports"]
    fn limits_child() {
        let root = std::env::current_dir().unwrap();
        let dist = wine::dist();
        let frames = root.join("frames").exists();
        let mut options = Options::new(
            root.join(if frames { "d3d9.exe" } else { "popup_menu.exe" }),
            root.join("data"),
        );
        options.headless = true;
        options.codepage = Some(1252);
        options.wine_prefix = Some(root.join("prefix"));
        options.frames = frames.then_some(1);
        options.headless_gpu = frames;
        options.seconds = Some(if frames { 20. } else { 0.1 });
        options.report = Some(root.join("final.json"));
        options.screenshot = frames.then(|| root.join("final.png"));
        if root.join("failure").exists() {
            let wake = WakeEvent::new().unwrap();
            let mut background = adv_sync::background::Builder::new(wake.clone()).unwrap();
            let sender = background
                .sender_with_capacity_wake(8, 8, wake.clone())
                .unwrap();
            let mut service = background.start().unwrap();
            let keys = Arc::new(KeyState::default());
            let host = Host {
                background: sender.into_local(),

                capture: None,
                gpu: None,

                pacer: None,
            };
            let mut session = start(
                &mut WineHost::default(),
                &options,
                &dist,
                wake.clone(),
                &keys,
                host,
            )
            .unwrap();
            session.machine.set_execution_budget(Some(Duration::ZERO));
            let (code, _, summary) =
                drive(&options, session, None, &keys, &wake, None, Instant::now()).unwrap();
            assert_eq!(code, 1);
            assert!(summary.failure.is_some());
            service.shutdown();
        } else {
            assert_eq!(run(&options, &dist).unwrap(), 0);
        }
    }

    // spec: WINE-UI-5, WINE-SES-7
    #[test]
    fn final_reports_cover_limits_and_failure() {
        let wine::Wine { dist: _, probes } = wine::wine();
        let root = std::env::temp_dir().join(format!("adv-wine-limits-{}", std::process::id()));
        for mode in ["time", "frames", "failure"] {
            let frames = mode == "frames";
            let directory = root.join(mode);
            std::fs::create_dir_all(&directory).unwrap();
            if frames {
                std::fs::write(directory.join("frames"), "1").unwrap();
            } else if mode == "failure" {
                std::fs::write(directory.join("failure"), "1").unwrap();
            }
            let exe = if frames { "d3d9.exe" } else { "popup_menu.exe" };
            std::fs::copy(Path::new(&probes).join(exe), directory.join(exe)).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "wine::tests::limits_child",
                    "--nocapture",
                ])
                .current_dir(&directory)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let report = std::fs::read_to_string(directory.join("final.json")).unwrap();
            let reason = match mode {
                "frames" => "frame_limit",
                "failure" => "guest_failure",
                _ => "time_limit",
            };
            assert!(
                report.contains(&format!("\"stop_reason\": \"{reason}\"")),
                "{report}"
            );
            assert!(report.contains("\"guest_arch\": \"x86\""), "{report}");
            assert!(report.contains("\"pe_format\": \"PE32\""), "{report}");
            assert!(report.contains("\"pe_subsystem\": "), "{report}");
            assert!(report.contains("\"windowed\": false"), "{report}");
            assert!(report.contains("\"host_features\": "), "{report}");
            assert!(report.contains("\"host_features_detected\": "), "{report}");
            assert!(report.contains("\"guest_exit_code\": null"), "{report}");
            assert!(
                report.contains("\"pcm\": {\"queued_blocks\": ")
                    && report.contains("\"missing_output_frames\": 0,"),
                "{report}"
            );
            if frames {
                assert!(report.contains("\"frames\": 1,"), "{report}");
            }
            if frames {
                assert!(
                    std::fs::metadata(directory.join("final.png"))
                        .unwrap()
                        .len()
                        > 0
                );
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    // spec: WINE-UI-1, WINE-UI-2, WINE-UI-3, WINE-UI-4, WINE-UI-5, WINE-UI-6, WINE-SES-7
    #[test]
    #[ignore = "subprocess entry for the headless control test"]
    fn headless_control_child() {
        let root = std::env::current_dir().unwrap();
        let dist = wine::dist();
        let mut options = Options::new(root.join("popup_menu.exe"), root.join("data"));
        options.wine = Some(dist.clone());
        options.wine_prefix = Some(root.join("prefix"));
        options.headless = true;
        options.debug = true;
        options.control_stdin = true;
        options.codepage = Some(1252);
        options.seconds = Some(60.);
        options.report = Some(root.join("final.json"));
        options.host_profile = Some(root.join("host.csv"));
        options.schedule_profile = Some(root.join("schedule.tsv"));
        options.profile = true;
        assert_eq!(run(&options, Path::new(&dist)).unwrap(), 0);
    }

    // spec: WINE-UI-1, WINE-UI-2, WINE-UI-3, WINE-UI-4, WINE-UI-5, WINE-UI-6, WINE-SES-7
    #[test]
    fn headless_wine_control() {
        let wine::Wine {
            dist: _dist,
            probes,
        } = wine::wine();
        let root = std::env::temp_dir().join(format!("adv-wine-control-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::copy(
            Path::new(&probes).join("popup_menu.exe"),
            root.join("popup_menu.exe"),
        )
        .unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "wine::tests::headless_control_child",
                "--nocapture",
            ])
            .current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                send.send(line.unwrap()).unwrap();
            }
        });
        let mut transcript = String::new();
        let mut next = || {
            let line = receive
                .recv_timeout(Duration::from_secs(90))
                .expect("headless control output");
            transcript.push_str(&line);
            transcript.push('\n');
            line
        };
        let address = loop {
            let line = next();
            if let Some(address) = line.strip_prefix("memory=") {
                break address.to_owned();
            }
        };
        let socket = std::fs::read_dir(super::super::debug::socket_dir())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(&format!("{}-", child.id()))
            })
            .expect("Wine debugger socket");
        let mut debug = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        debug
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut debug_reader = BufReader::new(debug.try_clone().unwrap());
        let mut debug_command = |text: &str| {
            writeln!(debug, "test {text}").unwrap();
            let mut reply = String::new();
            debug_reader.read_line(&mut reply).unwrap();
            assert!(reply.contains("\"id\":\"test\""), "{reply}");
            assert!(reply.contains("\"ok\":true"), "{text}: {reply}");
            reply
        };
        {
            let mut command = |text: &str| {
                writeln!(input, "{text}").unwrap();
                input.flush().unwrap();
                loop {
                    let line = next();
                    if line.starts_with("control ") {
                        break line;
                    }
                }
            };
            loop {
                let menus = command("menus");
                if menus.contains("42:0:/More/Nested choice") {
                    assert!(menus.contains("enabled=true"), "{menus}");
                    break;
                }
            }
            assert_eq!(
                command(&format!("memory 0x{address} 4")),
                format!("control ok memory 0x{} 19283746", address.to_lowercase())
            );
            assert!(command("memory 0 4").starts_with("control error "));
            let report_path = root.join("before.json");
            assert!(
                command(&format!("report {}", report_path.display()))
                    .starts_with("control ok report ")
            );
            let report = std::fs::read_to_string(&report_path).unwrap();
            let hash = report
                .split_once("\"frame_fnv1a64\": \"")
                .unwrap()
                .1
                .split('"')
                .next()
                .unwrap();
            let latched = command(&format!("await-frame {hash} 2000 current"));
            assert!(
                latched.starts_with("control ok await-frame hash="),
                "{latched}"
            );
            assert!(latched.contains("frozen=true"), "{latched}");
            // Boundary requests must still be served while the frame gate freezes the guest.
            assert!(debug_command("info").contains("stack=wine"));
            assert!(debug_command("modules").contains("popup_menu.exe"));
            assert!(debug_command("threads").contains("tid 0x"));
            assert!(debug_command("stack 0 8").contains("context 0 esp"));
            assert!(debug_command(&format!("mem 0x{address} 4")).contains("19 28 37 46"));
            assert!(debug_command(&format!("dis 0x{address} 1")).contains("pid 0x"));
            assert!(debug_command("calls 8").contains("NT/Unix"));
            assert!(debug_command("gaps").contains("no called API gaps"));
            debug_command("slow reset");
            debug_command("slow");
            assert!(debug_command("report").contains("scene_gate"));
            assert!(debug_command("timeline").contains("busy_us"));
            debug_command("samples 1");
            debug_command("mark wine-test");
            let snapshot = debug_command("snap wine-test");
            assert!(snapshot.contains("== modules"));
            assert!(snapshot.contains("popup_menu.exe"));
            let snapshots = root.join("data/debug");
            assert!(std::fs::read_dir(&snapshots).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with("-wine-test.txt")
            }));
            let frozen_path = root.join("frozen.json");
            command(&format!("report {}", frozen_path.display()));
            let frozen = std::fs::read_to_string(&frozen_path).unwrap();
            assert!(frozen.contains("\"frozen\":true"));
            assert_eq!(
                report.split_once("\"frames\": ").unwrap().1.lines().next(),
                frozen.split_once("\"frames\": ").unwrap().1.lines().next()
            );
            assert!(command("reset-metrics").starts_with("control ok reset-metrics start_frame="));
            let reset_path = root.join("reset.json");
            command(&format!("report {}", reset_path.display()));
            let reset = std::fs::read_to_string(&reset_path).unwrap();
            assert!(reset.contains("\"frames\": 0,"), "{reset}");
            assert!(reset.contains("\"idle_waits\": 0,"), "{reset}");
            assert!(
                reset.contains("\"idle_wait_seconds\": 0.000000,"),
                "{reset}"
            );
            assert!(reset.contains("\"first_frame_seconds\": null,"), "{reset}");
            assert!(reset.contains("\"frame_observations\": 0"), "{reset}");
            for unavailable in ["api", "codec_kernels", "graphics_memory"] {
                assert!(
                    !reset.contains(&format!("\"{unavailable}\":")),
                    "{unavailable}"
                );
            }
            assert_eq!(command("resume"), "control ok resume");
            assert_eq!(command("menu 42"), "control ok menu 42");
        }
        loop {
            if next().starts_with("picked=42 ") {
                break;
            }
        }
        writeln!(input, "key 27").unwrap();
        input.flush().unwrap();
        drop(input);
        reader.join().unwrap();
        while let Ok(line) = receive.try_recv() {
            transcript.push_str(&line);
            transcript.push('\n');
        }
        assert!(child.wait().unwrap().success(), "{transcript}");
        assert!(
            !socket.exists(),
            "debugger socket remained after the session ended"
        );
        assert!(
            transcript.contains("picked=42 initialized=2 commands=0 syscommands=0"),
            "{transcript}"
        );
        assert!(
            transcript.contains("cancelled=0 initialized=0 commands=0 syscommands=0"),
            "{transcript}"
        );
        let final_report = std::fs::read_to_string(root.join("final.json")).unwrap();
        assert!(
            final_report.contains("\"stop_reason\": \"guest_exit\""),
            "{final_report}"
        );
        assert!(
            final_report.contains("\"guest_exit_code\": 0"),
            "{final_report}"
        );
        assert!(final_report.contains("\"failure\": null"), "{final_report}");
        for path in ["final.cpu.tsv", "host.csv", "schedule.tsv"] {
            assert!(
                std::fs::metadata(root.join(path)).unwrap().len() > 0,
                "{path}"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "subprocess entry for persistent code-index test"]
    fn persistent_code_index_child() {
        let root = std::env::current_dir().unwrap();
        let dist = wine::dist();
        let mode = std::fs::read_to_string(root.join("mode.txt")).unwrap();
        let mode = mode.trim();
        let exe = root.join("probe.exe");
        let meta = crate::inspect_pe_file(&exe).unwrap().unwrap();
        let data_dir = root.join("data");
        let prefix = root.join("prefix");

        let observed: Arc<std::sync::Mutex<Vec<crate::WarmIndexHints>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let observer_sink = observed.clone();
        let mut options = Options::new(exe.clone(), data_dir.clone());
        options.headless = true;
        options.codepage = Some(1252);
        options.wine_prefix = Some(prefix);
        options.seconds = Some(20.0);
        options.warm_code_index_observer = Some(Arc::new(move |hints| {
            observer_sink.lock().unwrap().push(hints.clone());
        }));

        let wake = WakeEvent::new().unwrap();
        let mut background = adv_sync::background::Builder::new(wake.clone()).unwrap();
        let sender = background
            .sender_with_capacity_wake(8, 8, wake.clone())
            .unwrap();
        let mut service = background.start().unwrap();
        let keys = Arc::new(KeyState::default());
        let host = Host {
            capture: None,
            background: sender.into_local(),
            gpu: None,
            pacer: None,
        };
        let session = start(
            &mut WineHost::default(),
            &options,
            &dist,
            wake.clone(),
            &keys,
            host,
        )
        .unwrap();
        let (_, session, _) =
            drive(&options, session, None, &keys, &wake, None, Instant::now()).unwrap();
        service.shutdown();

        let telemetry = session
            .machine
            .ext
            .try_get::<crate::CodeIndexTelemetry>()
            .cloned()
            .expect("code-index telemetry installed");
        let installed_hints = session
            .machine
            .ext
            .try_get::<crate::WarmIndexHints>()
            .cloned();
        let observed_hints = observed.lock().unwrap().clone();
        let key_digest = telemetry.key_digest.expect("key digest");
        std::fs::write(root.join("last-key.txt"), crate::hex_digest(&key_digest)).unwrap();

        match mode {
            "cold" => {
                assert_eq!(telemetry.status, crate::CodeIndexLoadStatus::ColdMiss);
                assert!(installed_hints.is_none());
                assert!(observed_hints.is_empty());
                assert!(
                    telemetry.persisted_entries.unwrap_or(0) >= 1,
                    "cold run must persist real observed entries"
                );
            }
            "warm" => {
                assert!(
                    matches!(
                        telemetry.status,
                        crate::CodeIndexLoadStatus::WarmHit { entries } if entries >= 1
                    ),
                    "expected WarmHit, got {:?}",
                    telemetry.status
                );
                let hints = installed_hints.expect("warm hints must be installed on machine.ext");
                assert!(!hints.is_empty());
                assert!(
                    hints
                        .rvas()
                        .iter()
                        .all(|&rva| rva < u64::from(meta.size_of_image)),
                    "warm hint RVAs must stay inside image bounds: {:?}",
                    hints.rvas()
                );
                assert_eq!(observed_hints, vec![hints.clone()]);
                let formatted = hints
                    .rvas()
                    .iter()
                    .map(|rva| format!("{rva:#x}"))
                    .collect::<Vec<_>>()
                    .join(",");
                std::fs::write(root.join("warm-rvas.txt"), formatted).unwrap();
            }
            "patched" => {
                assert_eq!(telemetry.status, crate::CodeIndexLoadStatus::ColdMiss);
                assert!(installed_hints.is_none());
                assert!(observed_hints.is_empty());
                assert!(telemetry.persisted_entries.unwrap_or(0) >= 1);
            }
            other => panic!("unexpected mode {other:?}"),
        }
    }

    #[test]
    fn code_index_skips_bootstrap_failure_with_no_target_observations() {
        struct EmptyResolver;
        impl adv_machine::Resolver for EmptyResolver {
            fn host_fn(&self, _: &str, _: &str) -> Option<adv_machine::HostFn> {
                None
            }
            fn provides(&self, _: &str) -> bool {
                false
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "adv-shell-code-index-bootstrap-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = crate::CodeIndexCache::open(&dir, crate::DEFAULT_MAX_CACHE_BYTES).unwrap();
        let meta = crate::PeMetadata {
            arch: crate::GuestArch::X86,
            machine: crate::GuestArch::X86.machine(),
            optional_magic: crate::GuestArch::X86.optional_magic(),
            characteristics: 0x0102,
            subsystem: crate::PeSubsystem::Gui,
            image_base: 0x0040_0000,
            entry_rva: 0x1000,
            size_of_image: 0x2_0000,
            sections: 3,
            is_dll: false,
            dotnet: false,
        };
        let key = crate::CodeCacheKey::current(meta.arch, [0x11; 32]);
        let mut machine = adv_machine::Machine::new(
            adv_runtime::Cpu::new(adv_machine::layout::PARK_ADDR, false).unwrap(),
            EmptyResolver,
            adv_machine::Clock::virtual_time(),
        )
        .unwrap();
        machine.sys.pid = 42;
        // Simulate process-wide Wine bootstrap activity strictly outside target PE,
        // PLUS unexecuted in-image redirect and direct_body registrations installed
        // at load time without execution evidence.
        machine.sys.host_calls = 500;
        machine
            .sys
            .redirects
            .insert(0x7bc1_2340, (1, Box::from([0x90u8; 4])));
        machine
            .sys
            .redirects
            .insert(0x0040_1200, (2, Box::from([0x90u8; 4])));
        machine
            .sys
            .direct_bodies
            .insert(0x0040_1400, adv_machine::service::TIME_GET_TIME.direct);
        machine.sys.recent.push(0, 1, 0x7bc1_9999);
        machine.cpu.executor_mut().state.eip = 0x7bc0_0100;
        // Even with the target PE mapped and load-time hooks registered inside it,
        // zero genuine execution observations exist inside the target PE.
        machine.sys.images.add(adv_machine::process::Image {
            name: "bootstrap_fail.exe".into(),
            base: 0x0040_0000,
            size: meta.size_of_image,
        });

        let startup = StartupCodeIndex {
            telemetry: crate::CodeIndexTelemetry {
                status: crate::CodeIndexLoadStatus::ColdMiss,
                key_digest: Some(key.digest()),
                warm_hints: None,
                persisted_entries: None,
            },
            active: Some(ActiveCodeIndex {
                cache: crate::CodeIndexCache::open(&dir, crate::DEFAULT_MAX_CACHE_BYTES)
                    .unwrap()
                    .into(),
                key,
                meta,
                target_name: Some("bootstrap_fail.exe".into()),
                prior: None,
                target_pid: Some(42),
                observed: BTreeMap::new(),
                dirty: false,
                retired_finalized: false,
                persisted_entries: None,
            }),
        };
        let tracker = install_session_code_index(&mut machine, None, startup);
        observe_target_machine(&machine, &tracker);
        drop(machine);

        // Must NOT synthesize a fake `entry_rva` or persist unexecuted load-time hooks.
        assert_eq!(cache.stats().unwrap().entries, 0);
        assert!(cache.load_index(&key).is_none());
        assert_eq!(tracker.lock().unwrap().telemetry.persisted_entries, None);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn code_index_persists_target_metadata_on_early_retirement_before_session_end() {
        struct EmptyResolver;
        impl adv_machine::Resolver for EmptyResolver {
            fn host_fn(&self, _: &str, _: &str) -> Option<adv_machine::HostFn> {
                None
            }
            fn provides(&self, _: &str) -> bool {
                false
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "adv-shell-code-index-retire-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = crate::CodeIndexCache::open(&dir, crate::DEFAULT_MAX_CACHE_BYTES).unwrap();
        let meta = crate::PeMetadata {
            arch: crate::GuestArch::X86,
            machine: crate::GuestArch::X86.machine(),
            optional_magic: crate::GuestArch::X86.optional_magic(),
            characteristics: 0x0102,
            subsystem: crate::PeSubsystem::Gui,
            image_base: 0x0040_0000,
            entry_rva: 0x1000,
            size_of_image: 0x3_0000,
            sections: 3,
            is_dll: false,
            dotnet: false,
        };
        let key = crate::CodeCacheKey::current(meta.arch, [0x22; 32]);

        // Target process runs relocated at 0x0120_0000 with PID 100.
        let mut target_machine = adv_machine::Machine::new(
            adv_runtime::Cpu::new(adv_machine::layout::PARK_ADDR, false).unwrap(),
            EmptyResolver,
            adv_machine::Clock::virtual_time(),
        )
        .unwrap();
        target_machine.sys.pid = 100;
        let relocated_base: u32 = 0x0120_0000;
        target_machine.sys.images.add(adv_machine::process::Image {
            name: "launcher.exe".into(),
            base: relocated_base,
            size: meta.size_of_image,
        });
        // Unexecuted load-time redirect & direct_body inside the target image
        // must NOT be persisted without execution evidence.
        target_machine
            .sys
            .redirects
            .insert(relocated_base + 0x1234, (1, Box::from([0x90u8; 4])));
        target_machine.sys.direct_bodies.insert(
            relocated_base + 0x1400,
            adv_machine::service::TIME_GET_TIME.direct,
        );
        // Genuine execution observations inside the target image.
        target_machine
            .sys
            .recent
            .push(0, 2, relocated_base + 0x1800);
        target_machine
            .sys
            .recent
            .push(0, 2, relocated_base + 0x1800);
        // Out-of-image Wine DLL addresses must be filtered out.
        target_machine
            .sys
            .redirects
            .insert(0x7bc2_0000, (3, Box::from([0x90u8; 4])));
        target_machine.sys.recent.push(0, 4, 0x7bc2_4444);
        target_machine.cpu.executor_mut().state.eip = relocated_base + 0x1950;

        let startup = StartupCodeIndex {
            telemetry: crate::CodeIndexTelemetry {
                status: crate::CodeIndexLoadStatus::ColdMiss,
                key_digest: Some(key.digest()),
                warm_hints: None,
                persisted_entries: None,
            },
            active: Some(ActiveCodeIndex {
                cache: crate::CodeIndexCache::open(&dir, crate::DEFAULT_MAX_CACHE_BYTES)
                    .unwrap()
                    .into(),
                key,
                meta: meta.clone(),
                target_name: Some("launcher.exe".into()),
                prior: None,
                target_pid: Some(100),
                observed: BTreeMap::new(),
                dirty: false,
                retired_finalized: false,
                persisted_entries: None,
            }),
        };
        // Session scope retains the tracker handle independently of the foreground machine.
        let session_tracker = install_session_code_index(&mut target_machine, None, startup);
        observe_target_machine(&target_machine, &session_tracker);

        // Wine switches to a child process and retires/drops the original target machine
        // BEFORE the session ends.
        drop(target_machine);

        // Original target's metadata must ALREADY be persisted upon retirement,
        // containing ONLY genuine execution observations (no unexecuted redirect/direct_body).
        let persisted = cache
            .load_index(&key)
            .expect("target index must persist when target machine retires");
        let persisted_rvas: Vec<u64> = persisted.entries.iter().map(|e| e.rva).collect();
        assert_eq!(persisted_rvas, vec![0x1800, 0x1950]);
        assert!(
            persisted.entries.iter().all(|e| {
                e.kind != crate::ENTRY_KIND_IMAGE_ENTRY
                    && e.kind != crate::ENTRY_KIND_REDIRECT
                    && e.kind != crate::ENTRY_KIND_DIRECT_BODY
                    && (e.flags & crate::ENTRY_FLAG_COMPILED) == 0
            }),
            "non-compiled observations must not be falsely flagged compiled: {:?}",
            persisted.entries
        );

        // Subsequent child process (PID 200) running in the same session must never
        // attribute its own PCs to the retired parent's cache key.
        let mut child_machine = adv_machine::Machine::new(
            adv_runtime::Cpu::new(adv_machine::layout::PARK_ADDR, false).unwrap(),
            EmptyResolver,
            adv_machine::Clock::virtual_time(),
        )
        .unwrap();
        child_machine.sys.pid = 200;
        child_machine.sys.images.add(adv_machine::process::Image {
            name: "launcher.exe".into(),
            base: relocated_base,
            size: meta.size_of_image,
        });
        child_machine.cpu.executor_mut().state.eip = relocated_base + 0x2222;
        observe_target_machine(&child_machine, &session_tracker);
        session_tracker.lock().unwrap().finalize_retired();

        let after_child = cache.load_index(&key).unwrap();
        assert_eq!(after_child, persisted);
        assert_eq!(
            session_tracker.lock().unwrap().telemetry.persisted_entries,
            Some(2)
        );
        assert!(
            session_tracker
                .lock()
                .unwrap()
                .active
                .as_ref()
                .unwrap()
                .retired_finalized
        );

        // Verify a failed retirement flush finalizes once and does not retry on later slices.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // SAFETY: geteuid has no preconditions.
            if unsafe { libc::geteuid() } != 0 {
                let fail_dir = dir.join("fail-once");
                let fail_cache =
                    crate::CodeIndexCache::open(&fail_dir, crate::DEFAULT_MAX_CACHE_BYTES).unwrap();
                let fail_key = crate::CodeCacheKey::current(meta.arch, [0x33; 32]);
                let mut fail_machine = adv_machine::Machine::new(
                    adv_runtime::Cpu::new(adv_machine::layout::PARK_ADDR, false).unwrap(),
                    EmptyResolver,
                    adv_machine::Clock::virtual_time(),
                )
                .unwrap();
                fail_machine.sys.pid = 300;
                fail_machine.sys.images.add(adv_machine::process::Image {
                    name: "launcher.exe".into(),
                    base: relocated_base,
                    size: meta.size_of_image,
                });
                fail_machine.cpu.executor_mut().state.eip = relocated_base + 0x1600;
                let fail_startup = StartupCodeIndex {
                    telemetry: crate::CodeIndexTelemetry {
                        status: crate::CodeIndexLoadStatus::ColdMiss,
                        key_digest: Some(fail_key.digest()),
                        warm_hints: None,
                        persisted_entries: None,
                    },
                    active: Some(ActiveCodeIndex {
                        cache: crate::CodeIndexCache::open(
                            &fail_dir,
                            crate::DEFAULT_MAX_CACHE_BYTES,
                        )
                        .unwrap()
                        .into(),
                        key: fail_key,
                        meta: meta.clone(),
                        target_name: Some("launcher.exe".into()),
                        prior: None,
                        target_pid: Some(300),
                        observed: BTreeMap::new(),
                        dirty: false,
                        retired_finalized: false,
                        persisted_entries: None,
                    }),
                };
                let fail_tracker =
                    install_session_code_index(&mut fail_machine, None, fail_startup);
                observe_target_machine(&fail_machine, &fail_tracker);
                // Make cache dir read-only so the single retirement flush fails cleanly.
                std::fs::set_permissions(&fail_dir, std::fs::Permissions::from_mode(0o555))
                    .unwrap();
                drop(fail_machine);
                assert!(
                    fail_tracker
                        .lock()
                        .unwrap()
                        .active
                        .as_ref()
                        .unwrap()
                        .retired_finalized
                );
                assert_eq!(
                    fail_tracker.lock().unwrap().telemetry.persisted_entries,
                    None
                );
                // Restore write permissions and call finalize_retired again (simulating later
                // child slices): must NOT retry synchronous disk writes.
                std::fs::set_permissions(&fail_dir, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
                fail_tracker.lock().unwrap().finalize_retired();
                assert_eq!(fail_cache.stats().unwrap().entries, 0);
            }
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn persistent_code_index_persists_consumes_warm_hints_and_invalidates_on_patch() {
        let wine::Wine { dist: _, probes } = wine::wine();
        let root =
            std::env::temp_dir().join(format!("adv-shell-warm-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let exe = root.join("probe.exe");
        std::fs::copy(probes.join("report_stub.exe"), &exe).unwrap();
        let meta = crate::inspect_pe_file(&exe).unwrap().unwrap();
        let data_dir = root.join("data");

        let run_child = |mode: &str| -> String {
            std::fs::write(root.join("mode.txt"), mode).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "wine::tests::persistent_code_index_child",
                    "--nocapture",
                ])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "mode={mode}\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            std::fs::read_to_string(root.join("last-key.txt")).unwrap()
        };

        // 1. Cold launch in fresh process: misses cleanly and persists genuinely
        //    observed target-image RVAs (never a synthetic fallback entry_rva).
        let cold_key = run_child("cold");
        let cache = crate::CodeIndexCache::open(
            data_dir.join("artifacts/code-index"),
            crate::DEFAULT_MAX_CACHE_BYTES,
        )
        .unwrap();
        assert_eq!(cache.stats().unwrap().entries, 1);
        let key1 = crate::CodeCacheKey::current(meta.arch, crate::hash_image_file(&exe).unwrap());
        assert_eq!(key1.hex_digest(), cold_key);
        let saved_index = cache
            .load_index(&key1)
            .expect("persisted TranslationIndex readable");
        assert!(!saved_index.entries.is_empty());
        for entry in &saved_index.entries {
            assert!(
                entry.rva < u64::from(meta.size_of_image) && entry.sample_count > 0,
                "invalid persisted target entry: {entry:?}"
            );
            assert!(
                entry.kind != crate::ENTRY_KIND_IMAGE_ENTRY
                    && entry.kind != crate::ENTRY_KIND_REDIRECT
                    && entry.kind != crate::ENTRY_KIND_DIRECT_BODY,
                "must persist genuinely executed target RVAs only: {:?}",
                saved_index.entries
            );
            if entry.kind != crate::ENTRY_KIND_NATIVE {
                assert_eq!(
                    entry.flags & crate::ENTRY_FLAG_COMPILED,
                    0,
                    "non-compiled observation must not carry ENTRY_FLAG_COMPILED: {entry:?}"
                );
            }
        }
        let expected_hints = saved_index
            .validate_for_image(&key1, &meta)
            .expect("persisted index must validate cleanly");
        let expected_rvas = expected_hints
            .rvas()
            .iter()
            .map(|rva| format!("{rva:#x}"))
            .collect::<Vec<_>>()
            .join(",");

        // 2. Warm launch in fresh process: loads, validates, and delivers the
        //    exact persisted target RVAs to `WarmIndexConsumer`.
        let warm_key = run_child("warm");
        assert_eq!(warm_key, cold_key);
        assert_eq!(cache.stats().unwrap().entries, 1);
        assert_eq!(
            std::fs::read_to_string(root.join("warm-rvas.txt")).unwrap(),
            expected_rvas
        );

        // 3. Mutate 1 single byte in the middle of the executable (preserving exact file length):
        // full streaming SHA-256 invalidates the key and triggers a cold miss.
        let mut exe_bytes = std::fs::read(&exe).unwrap();
        let original_len = exe_bytes.len();
        let mid = exe_bytes.len() / 2;
        let patch_offset = (mid..exe_bytes.len().saturating_sub(16))
            .find(|&pos| exe_bytes[pos..pos + 16].iter().all(|&b| b == 0))
            .map_or(mid, |pos| pos + 8);
        exe_bytes[patch_offset] ^= 0x01;
        assert_eq!(exe_bytes.len(), original_len);
        std::fs::write(&exe, &exe_bytes).unwrap();

        let patched_key = run_child("patched");
        assert_ne!(patched_key, cold_key);
        assert_eq!(cache.stats().unwrap().entries, 2);

        std::fs::remove_dir_all(&root).unwrap();
    }

    const SYNTHETIC_PE64_BASE: u64 = 0x1_4000_0000;

    pub(super) fn synthetic_pe64_executable(loop_iters: u32, exit_code: u32) -> Vec<u8> {
        let mut file = vec![0u8; 0x600];
        let mut put = |at: usize, bytes: &[u8]| file[at..at + bytes.len()].copy_from_slice(bytes);
        put(0, b"MZ");
        put(0x3c, &0x80u32.to_le_bytes());
        put(0x80, b"PE\0\0");
        put(0x84, &0x8664u16.to_le_bytes());
        put(0x86, &2u16.to_le_bytes());
        put(0x94, &240u16.to_le_bytes());
        put(0x96, &0x0022u16.to_le_bytes());
        let oh = 0x98;
        put(oh, &0x020bu16.to_le_bytes());
        put(oh + 24, &SYNTHETIC_PE64_BASE.to_le_bytes());
        for (offset, value) in [
            (16, 0x1000u32), // AddressOfEntryPoint
            (32, 4096),      // SectionAlignment
            (36, 512),       // FileAlignment
            (56, 0x4000),    // SizeOfImage
            (60, 512),       // SizeOfHeaders
            (68, 3),         // Subsystem = CUI
            (72, 0x10000),   // SizeOfStackReserve
            (80, 4096),      // SizeOfStackCommit
            (108, 16),       // NumberOfRvaAndSizes
        ] {
            put(oh + offset, &value.to_le_bytes());
        }
        for (i, name, rva, offset, flags) in [
            (0, b".text", 0x1000u32, 0x200u32, 0x6000_0020u32),
            (1, b".data", 0x3000, 0x400, 0xc000_0040),
        ] {
            let section = oh + 240 + i * 40;
            put(section, name);
            for (at, value) in [(8, 4096), (12, rva), (16, 512), (20, offset), (36, flags)] {
                put(section + at, &value.to_le_bytes());
            }
        }
        // Entry at RVA 0x1000: call helper at RVA 0x1020, then return EAX to Session64 exit thunk.
        put(0x200, &[0xe8, 0x1b, 0x00, 0x00, 0x00, 0xc3]);
        // Helper at RVA 0x1020: verify PEB64.ImageBaseAddress via GS:[0x60], loop `loop_iters`,
        // and return `exit_code` (or 1 if PEB64 image base were unexpectedly 0).
        let mut helper = Vec::new();
        helper.extend_from_slice(&[
            0x65, 0x48, 0x8b, 0x14, 0x25, 0x60, 0x00, 0x00, 0x00, // mov rdx, gs:[0x60]
            0x48, 0x8b, 0x4a, 0x10, // mov rcx, [rdx+0x10]
            0xb8,
        ]);
        helper.extend_from_slice(&exit_code.to_le_bytes()); // mov eax, exit_code
        helper.extend_from_slice(&[
            0x48, 0x85, 0xc9, // test rcx, rcx
            0x75, 0x05, // jnz +5
            0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
            0xb9,
        ]);
        helper.extend_from_slice(&loop_iters.to_le_bytes()); // mov ecx, loop_iters
        helper.extend_from_slice(&[
            0xff, 0xc9, // dec ecx
            0x75, 0xfc, // jnz -4
            0xc3, // ret
        ]);
        put(0x220, &helper);
        file
    }

    /// A program that writes `C:\\slot.sav` and then runs until it is stopped.
    fn saving_pe64_executable() -> Vec<u8> {
        let data = SYNTHETIC_PE64_BASE + 0x3000;
        let (handle, status, attributes) = (data, data + 0x10, data + 0x20);
        let (name, path) = (data + 0x50, data + 0x60);
        // Their numbers in Wine's table, as in Windows'.
        let (create_file, write_file) = (0x55, 8);
        let mut code = vec![0x48, 0x83, 0xec, 0x68]; // sub rsp, 104
        let mut call = |service: u32, of_handle: bool, arguments: &[u64]| {
            for (index, value) in arguments.iter().enumerate() {
                code.extend([0x48, 0xb8]); // mov rax, value
                code.extend(value.to_le_bytes());
                match index {
                    0 if of_handle => code.extend([0x4c, 0x8b, 0x10]), // mov r10, [rax]
                    0 => code.extend([0x49, 0x89, 0xc2]),              // mov r10, rax
                    1 => code.extend([0x48, 0x89, 0xc2]),              // mov rdx, rax
                    2 => code.extend([0x49, 0x89, 0xc0]),              // mov r8, rax
                    3 => code.extend([0x49, 0x89, 0xc1]),              // mov r9, rax
                    // mov [rsp + 8 + 8 * index], rax
                    _ => code.extend([0x48, 0x89, 0x44, 0x24, 8 + 8 * index as u8]),
                }
            }
            code.push(0xb8); // mov eax, service
            code.extend(service.to_le_bytes());
            code.extend([0x0f, 0x05]); // syscall
        };
        // Create the file for synchronous writes, then write to it.
        let create = [
            handle,
            0x4010_0000,
            attributes,
            status,
            0,
            0,
            7,
            2,
            0x20,
            0,
            0,
        ];
        call(create_file, false, &create);
        let write = [handle, 0, 0, 0, status, path, 8, 0, 0];
        call(write_file, true, &write);
        code.extend([0xeb, 0xfe]); // jmp $
        assert!(code.len() <= 0x200);
        let mut file = synthetic_pe64_executable(1, 0);
        file[0x200..][..code.len()].copy_from_slice(&code);
        let mut put = |at: u64, bytes: &[u8]| {
            file[(0x400 + at - data) as usize..][..bytes.len()].copy_from_slice(bytes);
        };
        let text: Vec<_> = r"\??\C:\slot.sav"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        // OBJECT_ATTRIBUTES, case-insensitive, and its UNICODE_STRING.
        put(attributes, &48u32.to_le_bytes());
        put(attributes + 16, &name.to_le_bytes());
        put(attributes + 24, &0x40u32.to_le_bytes());
        put(name, &(text.len() as u32 * 0x1_0001).to_le_bytes());
        put(name + 8, &path.to_le_bytes());
        put(path, &text);
        file
    }

    /// Run a program that saves until the front end has a snapshot of its saves,
    /// close it, and expect them again from a run whose screenshot failed.
    fn saves_outlast_a_failed_screenshot(options: &Options, dist: &Path, meta: &crate::PeMetadata) {
        let wake = WakeEvent::new().unwrap();
        let (worker, mut ui) =
            frontend::channel(wake.clone(), Arc::new(KeyState::default())).unwrap();
        let error = std::thread::scope(|scope| {
            let session = scope.spawn(move || {
                let mut host = Host64::headless(options).unwrap();
                host.wake = wake;
                let environment = &mut WineHost::default();
                let started = Instant::now();
                run_amd64_session(
                    environment,
                    options,
                    dist,
                    meta,
                    Some(worker),
                    host,
                    started,
                )
                .err()
            });
            // The first snapshot can come before the write.
            loop {
                let (reply, snapshot) = std::sync::mpsc::sync_channel(1);
                ui.send(window::Event::SaveSnapshot(reply));
                let snapshot = snapshot.recv().expect("the session ended early");
                if snapshot.is_some_and(|saves| !saves.settle_offline().is_empty()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            ui.send(window::Event::Close);
            session.join().unwrap()
        });
        let error = error.expect("nothing was there to capture");
        assert_eq!(error.message, "guest has not presented a frame");
        let saves = error.saves.expect("the saves the snapshot had shown");
        assert!(!saves.entries.is_empty(), "{saves:?}");
    }

    fn synthetic_x86_64_ntdll() -> Vec<u8> {
        let mut file = synthetic_pe64_executable(1, 0);
        // Mark as DLL with a distinct preferred base.
        file[0x96..0x98].copy_from_slice(&0x2002u16.to_le_bytes());
        file[0xb0..0xb8].copy_from_slice(&(SYNTHETIC_PE64_BASE + 0x1000_0000).to_le_bytes());
        // Export table at RVA 0x3100 (file offset 0x500) exporting KiUserExceptionDispatcher -> RVA 0x1060.
        let export_dir = 0x98 + 112;
        file[export_dir..export_dir + 8]
            .copy_from_slice([0x3100u32, 0x80].map(u32::to_le_bytes).as_flattened());
        file[0x510..0x528].copy_from_slice(
            [1u32, 1, 1, 0x3130, 0x3134, 0x3138]
                .map(u32::to_le_bytes)
                .as_flattened(),
        );
        file[0x530..0x538]
            .copy_from_slice([0x1060u32, 0x3140].map(u32::to_le_bytes).as_flattened());
        let name = b"KiUserExceptionDispatcher\0";
        file[0x540..0x540 + name.len()].copy_from_slice(name);
        file[0x260..0x262].copy_from_slice(&[0x0f, 0x0b]); // ud2
        file
    }

    fn prepare_unified_wine_dist(root: &Path) -> std::path::PathBuf {
        let real = wine::dist();
        if real.join("lib/wine/x86_64-windows/ntdll.dll").is_file() {
            return real;
        }
        let dist = root.join("unified-dist");
        let native = dist.join("lib/wine/x86_64-windows");
        let template = dist.join("share/hitode/prefix");
        std::fs::create_dir_all(&native).unwrap();
        std::fs::write(native.join("ntdll.dll"), synthetic_x86_64_ntdll()).unwrap();
        std::fs::create_dir_all(&template).unwrap();
        for path in [
            "lib/wine/i386-windows",
            "lib/wine/i386-unix",
            "share/wine",
            "share/hitode/identity",
            "share/hitode/prefix/drive_c",
        ] {
            let target = dist.join(path);
            if !target.exists() {
                std::os::unix::fs::symlink(real.join(path), &target).unwrap();
            }
        }
        let actual = real.join("share/hitode/prefix");
        for file in ["system.reg", "user.reg", "userdef.reg", "links.tsv"] {
            std::fs::copy(actual.join(file), template.join(file)).unwrap();
        }
        dist
    }

    #[test]
    #[ignore = "subprocess entry for live Win64 Session64 integration test"]
    fn win64_session_child() {
        let root = std::env::current_dir().unwrap();
        let mode = std::fs::read_to_string(root.join("mode.txt")).unwrap();
        let mode = mode.trim();
        let dist = std::path::PathBuf::from(
            std::fs::read_to_string(root.join("dist.txt"))
                .unwrap()
                .trim(),
        );
        let exe = root.join("guest64.exe");
        let meta = crate::inspect_pe_file(&exe).unwrap().unwrap();
        assert_eq!(meta.arch, crate::GuestArch::Amd64);
        let data_dir = root.join("data");
        let prefix = root.join("prefix");
        let report_path = root.join(format!("report-{mode}.json"));

        let observed: Arc<std::sync::Mutex<Vec<crate::WarmIndexHints>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let observer_sink = observed.clone();

        let mut options = Options::new(exe.clone(), data_dir.clone());
        options.headless = mode != "windowed";
        options.codepage = Some(1252);
        options.wine_prefix = Some(prefix);
        options.report = Some(report_path.clone());
        // The unified distribution runs Wine's loader before the helper loop.
        options.seconds = Some(if mode == "timeout" { 0.5 } else { 20.0 });
        options.warm_code_index_observer = Some(Arc::new(move |hints| {
            observer_sink.lock().unwrap().push(hints.clone());
        }));

        if mode == "saving" {
            options.screenshot = Some(root.join("screenshot.png"));
            saves_outlast_a_failed_screenshot(&options, &dist, &meta);
            return;
        }
        if mode == "windowed" {
            let wake = WakeEvent::new().unwrap();
            let keys = Arc::new(KeyState::default());
            let (worker, _ui) = frontend::channel(wake.clone(), keys.clone()).unwrap();
            let mut background = adv_sync::background::Builder::new(wake.clone()).unwrap();
            let sender = background
                .sender_with_capacity_wake(4, 4, wake.clone())
                .unwrap();
            let mut service = background.start().unwrap();
            let finished = run_execution(
                &mut WineHost::default(),
                &options,
                &dist,
                worker,
                wake,
                keys,
                sender,
            )
            .expect("windowed Win64 run_execution should succeed");
            service.shutdown();
            assert_eq!(finished.exit_code, 42);
            assert_eq!(
                finished.summary.run.as_ref().map(|r| r.stop),
                Some(adv_report::StopReason::GuestExit)
            );
            assert_eq!(
                finished
                    .summary
                    .run
                    .as_ref()
                    .and_then(|r| r.exit_code.as_deref()),
                Some("0x2a")
            );
            let report_text = std::fs::read_to_string(&report_path).unwrap();
            assert!(
                report_text.contains("\"guest_arch\": \"amd64\""),
                "{report_text}"
            );
            assert!(
                report_text.contains("\"pe_format\": \"PE32+\""),
                "{report_text}"
            );
            assert!(report_text.contains("\"windowed\": true"), "{report_text}");
            assert!(
                report_text.contains("\"stop_reason\": \"guest_exit\""),
                "{report_text}"
            );
            assert!(
                report_text.contains("\"guest_exit_code\": 42"),
                "{report_text}"
            );
            assert!(report_text.contains("\"host_features\": "), "{report_text}");
            assert!(
                report_text.contains("\"host_features_detected\": "),
                "{report_text}"
            );
            assert!(
                report_text.contains("\"status\": \"warm_hit\""),
                "{report_text}"
            );
            assert!(
                report_text.contains("\"warmed_entries\": "),
                "{report_text}"
            );
            return;
        }

        let Ended64 {
            exit_code: code,
            summary,
            code_index: telemetry,
            ..
        } = run_amd64_session(
            &mut WineHost::default(),
            &options,
            &dist,
            &meta,
            None,
            Host64::headless(&options).unwrap(),
            Instant::now(),
        )
        .expect("live Win64 Session64 execution should succeed");

        let report_text = std::fs::read_to_string(&report_path).unwrap();
        assert!(
            report_text.contains("\"guest_arch\": \"amd64\""),
            "{report_text}"
        );
        assert!(
            report_text.contains("\"pe_format\": \"PE32+\""),
            "{report_text}"
        );
        assert!(report_text.contains("\"windowed\": false"), "{report_text}");
        let modules = report_text.split("\"module_index\": ").nth(1).unwrap();
        let module_count = |name: &str| -> u64 {
            let value = modules.split(&format!("\"{name}\": ")).nth(1).unwrap();
            let end = value.find([',', '}']).unwrap();
            value[..end].parse().unwrap()
        };
        // Real counters: this guest draws nothing and runs compiled throughout.
        assert!(
            report_text.contains("\"frames_presented\": 0,"),
            "{report_text}"
        );
        assert!(
            report_text.contains("\"interpreter_fallbacks\": 0,"),
            "{report_text}"
        );
        assert!(report_text.contains("\"host_features\": "), "{report_text}");
        assert!(
            report_text.contains("\"host_features_detected\": "),
            "{report_text}"
        );
        let key_digest = telemetry.key_digest.expect("AMD64 code-index key digest");
        std::fs::write(root.join("last-key.txt"), crate::hex_digest(&key_digest)).unwrap();
        let observed_hints = observed.lock().unwrap().clone();

        match mode {
            "cold" => {
                assert_eq!(code, 42);
                assert_eq!(
                    summary.run.as_ref().map(|r| r.stop),
                    Some(adv_report::StopReason::GuestExit)
                );
                assert!(
                    report_text.contains("\"stop_reason\": \"guest_exit\""),
                    "{report_text}"
                );
                assert!(
                    report_text.contains("\"guest_exit_code\": 42"),
                    "{report_text}"
                );
                assert!(
                    report_text.contains("\"status\": \"cold_miss\""),
                    "{report_text}"
                );
                assert!(
                    report_text.contains("\"warm_hints\": 0, \"warmed_entries\": 0"),
                    "{report_text}"
                );
                assert_eq!(telemetry.status, crate::CodeIndexLoadStatus::ColdMiss);
                assert!(observed_hints.is_empty());
                assert_eq!(module_count("warm_hints"), 0);
                assert!(
                    telemetry.persisted_entries.unwrap_or(0) >= 1,
                    "cold AMD64 launch must persist observed target RVAs"
                );
            }
            "warm" => {
                assert_eq!(code, 42);
                assert!(
                    report_text.contains("\"status\": \"warm_hit\""),
                    "{report_text}"
                );
                assert!(
                    report_text.contains("\"warmed_entries\": "),
                    "{report_text}"
                );
                assert!(
                    matches!(
                        telemetry.status,
                        crate::CodeIndexLoadStatus::WarmHit { entries } if entries >= 1
                    ),
                    "expected WarmHit, got {:?}",
                    telemetry.status
                );
                let hints = telemetry
                    .warm_hints
                    .clone()
                    .expect("warm hints must be populated");
                assert!(!hints.is_empty());
                // DLL entries count apart from the program's own.
                if dist
                    .join("lib/wine/x86_64-windows/kernelbase.dll")
                    .is_file()
                {
                    assert!(module_count("hinted_images") > 0, "{report_text}");
                    assert!(module_count("warm_hints") > 0, "{report_text}");
                }
                assert!(
                    hints
                        .rvas()
                        .iter()
                        .all(|&rva| rva < u64::from(meta.size_of_image)),
                    "warm hint RVAs must stay inside image bounds: {:?}",
                    hints.rvas()
                );
                assert_eq!(observed_hints, vec![hints.clone()]);
                let formatted = hints
                    .rvas()
                    .iter()
                    .map(|rva| format!("{rva:#x}"))
                    .collect::<Vec<_>>()
                    .join(",");
                std::fs::write(root.join("warm-rvas.txt"), formatted).unwrap();
            }
            "patched" => {
                assert_eq!(code, 42);
                assert_eq!(telemetry.status, crate::CodeIndexLoadStatus::ColdMiss);
                assert!(observed_hints.is_empty());
                assert!(telemetry.persisted_entries.unwrap_or(0) >= 1);
            }
            "timeout" => {
                assert_eq!(code, 0);
                assert!(
                    report_text.contains("\"stop_reason\": \"time_limit\""),
                    "{report_text}"
                );
                // Slicing through the helper loop must observe live RIP + stack caller return RVA.
                assert!(telemetry.persisted_entries.unwrap_or(0) >= 2);
            }
            other => panic!("unexpected mode {other:?}"),
        }
    }

    // spec: WINE-SES-1, WINE-SES-3
    #[test]
    fn win64_session_executes_pe32_plus_and_persists_code_index() {
        let root = std::env::temp_dir().join(format!("adv-shell-win64-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let exe = root.join("guest64.exe");
        std::fs::write(&exe, synthetic_pe64_executable(128, 42)).unwrap();
        let meta = crate::inspect_pe_file(&exe).unwrap().unwrap();
        assert_eq!(meta.arch, crate::GuestArch::Amd64);

        // When the installed Wine dist is i386-only, verify crisp unified-dist error.
        let real = wine::dist();
        if !real.join("lib/wine/x86_64-windows/ntdll.dll").is_file() {
            let mut opts = Options::new(exe.clone(), root.join("reject-data"));
            opts.headless = true;
            opts.codepage = Some(1252);
            let err = run(&opts, &real).unwrap_err();
            assert!(err.contains("AMD64 (PE32+)"), "{err}");
            assert!(err.contains("unified Win64+WoW64"), "{err}");
            assert!(err.contains("i386-only"), "{err}");
        }

        let unified = prepare_unified_wine_dist(&root);
        std::fs::write(root.join("dist.txt"), unified.to_str().unwrap()).unwrap();

        let run_child = |mode: &str| -> String {
            std::fs::write(root.join("mode.txt"), mode).unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "wine::tests::win64_session_child",
                    "--nocapture",
                ])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "mode={mode}\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            std::fs::read_to_string(root.join("last-key.txt")).unwrap_or_default()
        };

        // 1. Cold PE32+ launch: boots Session64, executes real AMD64 code, returns 42, persists index.
        let cold_key = run_child("cold");
        let cache = crate::CodeIndexCache::open(
            root.join("data/artifacts/code-index"),
            crate::DEFAULT_MAX_CACHE_BYTES,
        )
        .unwrap();
        // With a real Wine, the DLLs which ran have an index each.
        let synthetic = unified != real;
        assert_eq!(cache.stats().unwrap().entries == 1, synthetic);
        let key1 = crate::CodeCacheKey::current(
            crate::GuestArch::Amd64,
            crate::hash_image_file(&exe).unwrap(),
        );
        assert_eq!(key1.hex_digest(), cold_key);
        let saved = cache
            .load_index(&key1)
            .expect("persisted AMD64 TranslationIndex readable");
        assert!(!saved.entries.is_empty());
        assert!(
            saved.entries.iter().all(|e| {
                e.rva < u64::from(meta.size_of_image)
                    && e.sample_count > 0
                    && e.kind != crate::ENTRY_KIND_IMAGE_ENTRY
                    && (e.flags & crate::ENTRY_FLAG_COMPILED) == 0
            }),
            "unexpected persisted AMD64 entries: {:?}",
            saved.entries
        );
        let expected_hints = saved
            .validate_for_image(&key1, &meta)
            .expect("persisted AMD64 index must validate");
        let expected_rvas = expected_hints
            .rvas()
            .iter()
            .map(|rva| format!("{rva:#x}"))
            .collect::<Vec<_>>()
            .join(",");

        // 2. Warm PE32+ launch: loads persisted index and delivers exact validated hints.
        let warm_key = run_child("warm");
        assert_eq!(warm_key, cold_key);
        assert_eq!(
            std::fs::read_to_string(root.join("warm-rvas.txt")).unwrap(),
            expected_rvas
        );

        // 3. Windowed `run_execution` route also executes PE32+ cleanly and returns Finished.
        run_child("windowed");

        // 4. Patching 1 byte inside `.data` invalidates full SHA-256 key -> ColdMiss.
        let mut patched = std::fs::read(&exe).unwrap();
        patched[0x480] ^= 0x01;
        std::fs::write(&exe, patched).unwrap();
        let before = cache.stats().unwrap().entries;
        let patched_key = run_child("patched");
        assert_ne!(patched_key, cold_key);
        assert_eq!(cache.stats().unwrap().entries, before + 1);

        // 5. Long-running loop honors `--seconds` and captures multi-site RIP + stack caller RVAs.
        std::fs::write(&exe, synthetic_pe64_executable(u32::MAX, 0)).unwrap();
        let timeout_key = run_child("timeout");
        let key3 = crate::CodeCacheKey::current(
            crate::GuestArch::Amd64,
            crate::hash_image_file(&exe).unwrap(),
        );
        assert_eq!(key3.hex_digest(), timeout_key);
        let loop_index = cache.load_index(&key3).unwrap();
        assert!(
            loop_index
                .entries
                .iter()
                .any(|e| e.kind == crate::ENTRY_KIND_CALLER_SITE && e.rva == 0x1005),
            "expected helper call return RVA 0x1005 in {:?}",
            loop_index.entries
        );

        // 6. What the player's front end saw of the saves does not take them from the end.
        std::fs::write(&exe, saving_pe64_executable()).unwrap();
        run_child("saving");

        std::fs::remove_dir_all(&root).unwrap();
    }

    // spec: WINE-UI-3, WINE-UI-5
    #[test]
    fn report_amd64_emits_consistent_schema_for_headless_and_windowed() {
        let meta = crate::inspect_pe_bytes(&synthetic_pe64_executable(1, 0)).unwrap();
        let options = Options::new(
            std::path::PathBuf::from("guest64.exe"),
            std::path::PathBuf::from("data"),
        );
        let outcome = Outcome {
            reason: "guest_exit",
            exit_code: Some(7),
            failure: None,
            screenshot_error: None,
        };
        let key = crate::CodeCacheKey::current(crate::GuestArch::Amd64, [0x42; 32]);
        let index = crate::TranslationIndex {
            image_base: meta.image_base,
            entry_rva: meta.entry_rva,
            size_of_image: meta.size_of_image,
            entries: vec![
                crate::IndexedEntry {
                    rva: 0x1000,
                    kind: crate::ENTRY_KIND_NATIVE,
                    flags: crate::ENTRY_FLAG_WARM_HINT,
                    sample_count: 5,
                },
                crate::IndexedEntry {
                    rva: 0x1020,
                    kind: crate::ENTRY_KIND_CALLER_SITE,
                    flags: crate::ENTRY_FLAG_WARM_HINT,
                    sample_count: 2,
                },
            ],
        };
        let warm_hints = index.validate_for_image(&key, &meta).unwrap();
        let telemetry = crate::CodeIndexTelemetry {
            status: crate::CodeIndexLoadStatus::WarmHit {
                entries: warm_hints.len(),
            },
            key_digest: Some(key.digest()),
            warm_hints: Some(warm_hints),
            persisted_entries: Some(3),
        };

        let mut frames = Frames64::default();
        frames.observe(5);
        let headless = report_amd64(
            &options,
            &meta,
            &Amd64ReportMetrics {
                windowed: false,
                started: Instant::now(),
                slices: 4,
                warmed_entries: 2,
                modules: "{}".into(),
                frames,
                interpreter_fallbacks: 3,
                audio: "\"enabled\": false".into(),
                scene_gate: control::SceneGate::default().json(),
                snapshot: Some((4, 2, 123)),
            },
            &outcome,
            &telemetry,
        );
        let windowed = report_amd64(
            &options,
            &meta,
            &Amd64ReportMetrics {
                windowed: true,
                started: Instant::now(),
                slices: 4,
                warmed_entries: 2,
                modules: "{}".into(),
                frames,
                interpreter_fallbacks: 3,
                audio: "\"enabled\": false".into(),
                scene_gate: control::SceneGate::default().json(),
                snapshot: None,
            },
            &outcome,
            &telemetry,
        );

        assert!(headless.contains("\"frame_fnv1a64\": \"000000000000007b\""));
        assert!(!windowed.contains("frame_fnv1a64"));
        assert!(headless.contains("\"scene_gate\": {"));
        let expected_features = format!(
            "\"host_features\": {}",
            json(&adv_runtime::HostFeatures::get().to_string())
        );
        let expected_detected = format!(
            "\"host_features_detected\": {}",
            json(&adv_runtime::HostFeatures::detected().to_string())
        );
        for (report, expected_windowed) in [
            (&headless, "\"windowed\": false"),
            (&windowed, "\"windowed\": true"),
        ] {
            assert!(
                report.starts_with("{\n  ") && report.ends_with("\n}\n"),
                "{report}"
            );
            assert!(report.contains("\"guest_arch\": \"amd64\""), "{report}");
            assert!(report.contains("\"pe_format\": \"PE32+\""), "{report}");
            assert!(report.contains("\"pe_subsystem\": \"cui\""), "{report}");
            assert!(report.contains(expected_windowed), "{report}");
            assert!(
                report.contains("\"stop_reason\": \"guest_exit\""),
                "{report}"
            );
            assert!(report.contains("\"guest_exit_code\": 7"), "{report}");
            assert!(report.contains("\"slices\": 4"), "{report}");
            assert!(report.contains("\"frames\": 5"), "{report}");
            assert!(report.contains("\"frames_presented\": 5"), "{report}");
            assert!(report.contains("\"interpreter_fallbacks\": 3"), "{report}");
            assert!(report.contains(&expected_features), "{report}");
            assert!(report.contains(&expected_detected), "{report}");
            assert!(
                report.contains(
                    "\"code_index\": {\"status\": \"warm_hit\", \"warm_hints\": 2, \"warmed_entries\": 2, \"persisted_entries\": 3}"
                ),
                "{report}"
            );
        }
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;

    // spec: WINE-IN-1, AND-APP-14, AND-APP-21
    #[test]
    fn input_sequencer_separates_direct_tap_move_and_press_until_injected_and_settled() {
        let mut seq = InputSequencer::default();
        let t0 = Instant::now();
        let mut sent = Vec::new();
        let record = |sent: &mut Vec<(u32, u32)>, input: SequencedInput| -> Result<bool, ()> {
            sent.push((input.message, input.lparam));
            Ok(true)
        };
        let point = 100 | (200 << 16);
        seq.push(
            SequencedInput {
                target: PointerTarget::Frame,
                message: 0x200,
                wparam: 0,
                lparam: point,
            },
            t0,
            |i| record(&mut sent, i),
        )
        .unwrap();
        seq.push(
            SequencedInput {
                target: PointerTarget::Frame,
                message: 0x201,
                wparam: 1,
                lparam: point,
            },
            t0,
            |i| record(&mut sent, i),
        )
        .unwrap();
        // Move was queued immediately; Press is held behind the hover barrier.
        assert_eq!(sent, vec![(0x200, point)]);
        assert!(seq.has_pending());

        // While ProcessEvents has not drained WM_MOUSEMOVE, Press stays held
        // even if frames advance or 20 ms pass (e.g. slow A12 frame / JIT compile).
        seq.advance(
            GuestProgress {
                now: t0 + Duration::from_millis(20),
                move_pending: true,
                button_pending: false,
                presented_frames: 5,
                idle_waits: 0,
            },
            |i| record(&mut sent, i),
        )
        .unwrap();
        assert_eq!(sent, vec![(0x200, point)]);

        // ProcessEvents drains WM_MOUSEMOVE -> enters Settling at frame 5.
        let t_inject = t0 + Duration::from_millis(22);
        seq.advance(
            GuestProgress {
                now: t_inject,
                move_pending: false,
                button_pending: false,
                presented_frames: 5,
                idle_waits: 0,
            },
            |i| record(&mut sent, i),
        )
        .unwrap();
        assert_eq!(sent, vec![(0x200, point)]);

        // A 1000-FPS frame 1 ms later is not enough for a 60 Hz logic tick.
        seq.advance(
            GuestProgress {
                now: t_inject + Duration::from_millis(1),
                move_pending: false,
                button_pending: false,
                presented_frames: 6,
                idle_waits: 0,
            },
            |i| record(&mut sent, i),
        )
        .unwrap();
        assert_eq!(sent, vec![(0x200, point)]);

        // Once both a guest frame and 16 ms elapsed, Press is dispatched.
        seq.advance(
            GuestProgress {
                now: t_inject + Duration::from_millis(16),
                move_pending: false,
                button_pending: false,
                presented_frames: 6,
                idle_waits: 0,
            },
            |i| record(&mut sent, i),
        )
        .unwrap();
        assert_eq!(sent, vec![(0x200, point), (0x201, point)]);
        assert!(!seq.has_pending());
    }

    // spec: WINE-IN-1, AND-APP-14
    #[test]
    fn input_sequencer_releases_still_screen_press_on_idle_and_keeps_same_spot_zero_delay() {
        let mut seq = InputSequencer::default();
        let t0 = Instant::now();
        let mut sent = Vec::new();
        let record = |sent: &mut Vec<(u32, u32)>, input: SequencedInput| -> Result<bool, ()> {
            sent.push((input.message, input.lparam));
            Ok(true)
        };
        let point = 40 | (80 << 16);

        // First direct tap at a new point settles as soon as a 0-FPS guest goes idle.
        seq.push(
            SequencedInput {
                target: PointerTarget::Frame,
                message: 0x200,
                wparam: 0,
                lparam: point,
            },
            t0,
            |i| record(&mut sent, i),
        )
        .unwrap();
        seq.push(
            SequencedInput {
                target: PointerTarget::Frame,
                message: 0x201,
                wparam: 1,
                lparam: point,
            },
            t0,
            |i| record(&mut sent, i),
        )
        .unwrap();
        seq.advance(
            GuestProgress {
                now: t0 + Duration::from_millis(2),
                move_pending: false,
                button_pending: false,
                presented_frames: 1,
                idle_waits: 10,
            },
            |i| record(&mut sent, i),
        )
        .unwrap();
        seq.advance(
            GuestProgress {
                now: t0 + Duration::from_millis(3),
                move_pending: false,
                button_pending: false,
                presented_frames: 1,
                idle_waits: 11,
            },
            |i| record(&mut sent, i),
        )
        .unwrap();
        assert_eq!(sent, vec![(0x200, point), (0x201, point)]);

        // Complete the Press barrier, release, then verify a same-spot second tap
        // (or trackpad click with unchanged cursor) incurs zero barrier delay.
        seq.advance(
            GuestProgress {
                now: t0 + Duration::from_millis(5),
                move_pending: false,
                button_pending: false,
                presented_frames: 1,
                idle_waits: 11,
            },
            |i| record(&mut sent, i),
        )
        .unwrap();
        seq.advance(
            GuestProgress {
                now: t0 + Duration::from_millis(6),
                move_pending: false,
                button_pending: false,
                presented_frames: 1,
                idle_waits: 12,
            },
            |i| record(&mut sent, i),
        )
        .unwrap();
        seq.push(
            SequencedInput {
                target: PointerTarget::Frame,
                message: 0x202,
                wparam: 0,
                lparam: point,
            },
            t0 + Duration::from_millis(10),
            |i| record(&mut sent, i),
        )
        .unwrap();
        sent.clear();

        // Second tap at the exact same point dispatches Move + Press immediately.
        seq.push(
            SequencedInput {
                target: PointerTarget::Frame,
                message: 0x200,
                wparam: 0,
                lparam: point,
            },
            t0 + Duration::from_millis(20),
            |i| record(&mut sent, i),
        )
        .unwrap();
        seq.push(
            SequencedInput {
                target: PointerTarget::Frame,
                message: 0x201,
                wparam: 1,
                lparam: point,
            },
            t0 + Duration::from_millis(20),
            |i| record(&mut sent, i),
        )
        .unwrap();
        assert_eq!(sent, vec![(0x200, point), (0x201, point)]);
        assert!(!seq.has_pending());
    }

    // spec: WINE-IN-1, AND-APP-14
    #[test]
    fn input_sequencer_never_blocks_continuous_moves_and_prevents_zero_ms_click_collapse() {
        let mut seq = InputSequencer::default();
        let t0 = Instant::now();
        let mut sent = Vec::new();
        let record = |sent: &mut Vec<(u32, u32)>, input: SequencedInput| -> Result<bool, ()> {
            sent.push((input.message, input.lparam));
            Ok(true)
        };
        // Smooth trackpad/mouse motion dispatches every move immediately.
        for x in 1..=4u32 {
            seq.push(
                SequencedInput {
                    target: PointerTarget::Frame,
                    message: 0x200,
                    wparam: 0,
                    lparam: x,
                },
                t0,
                |i| record(&mut sent, i),
            )
            .unwrap();
        }
        assert_eq!(sent, vec![(0x200, 1), (0x200, 2), (0x200, 3), (0x200, 4)]);
        assert!(!seq.has_pending());

        // A Press+Release arriving back-to-back after a stall never collapses to 0 ms.
        sent.clear();
        seq.reset();
        seq.push(
            SequencedInput {
                target: PointerTarget::Frame,
                message: 0x201,
                wparam: 1,
                lparam: 4,
            },
            t0,
            |i| record(&mut sent, i),
        )
        .unwrap();
        seq.push(
            SequencedInput {
                target: PointerTarget::Frame,
                message: 0x202,
                wparam: 0,
                lparam: 4,
            },
            t0,
            |i| record(&mut sent, i),
        )
        .unwrap();
        assert_eq!(sent, vec![(0x201, 4)]);
        assert!(seq.has_pending());

        // Reset on pause/focus loss drops queued clicks cleanly.
        seq.reset();
        assert!(!seq.has_pending());
    }
}
