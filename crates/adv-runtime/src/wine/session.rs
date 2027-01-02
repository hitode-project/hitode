//! A Wine session: the prefix, the in-process server and the process, and a
//! run loop that moves the server and host services along with the guest.
//!
//! The prefix keeps Wine's state between runs. A new one starts from the
//! installation's prefix template, what `wineboot --init` makes of an empty
//! prefix. Every prefix is a Win64 one: syswow64 links to the installation's
//! i386 modules, and system32 to the 64-bit ones while it has them. Outside drive C:, the program directory appears as `Games` on
//! D: or the next letter free of optical mounts. A Host boots the prefix server once
//! and keeps its volatile state between games. Game fonts are installed
//! after wineboot has finished.
mod debug;
mod files;
mod fonts;
mod fronts64;
pub use fronts64::{Host64, Win64Options};
mod family;
mod host;
mod hotpatch;
mod images64;
pub use images64::{ImageObserver64, MappedImage64};
mod installed;
mod interactive;
mod locale;
mod migration;
use family::Mixed;
pub use migration::migrate_prefix_to_win64;
mod polling64;
mod probes;
mod probes64;
mod registry;
pub mod saves;
mod threads64;
mod thunks;
mod unix64;
mod wide;
pub use adv_cpu::backend::GuestExt;
pub use adv_drv::user::WindowPlane;
pub use adv_machine::exception::Checkpoint;
pub use adv_nt::exception::{
    DispatchFailure, ExceptionCounts, LastUnsupported, Postmortem, Record, StubGaps, WINE_STUB,
};
/// Opens a file that may be one of Wine's own and not have its contents yet.
pub use adv_nt::file::bundled::open as open_system_file;
pub use adv_nt::identity::Images;
pub use debug::{
    RawDiagnostics, RawThreadSnapshot, current_stack_addresses, decode_fault_insn,
    guest_stack_addresses,
};
pub use files::{is_mono_runtime, mono_runtime, resolve_guest_c_path};
pub use fonts::{game_fonts, prefix_fonts};
pub use host::Host;
pub use installed::Installed;
pub use probes::{TextGuest, TextMachine, TextProbe};
pub use probes64::TextProbe64;
pub use registry::{
    RegistryReport, RegistryTree, RegistryValue, RegistryWatch, decode_codepage_text,
    validate_save_registry_root,
};
pub use saves::{
    AnchorPath, CandidateReason, ObservedCandidate, ObservedEntry, PendingSaves, SaveAnchor,
    SaveEntryKind, SaveObservation, SaveTrackingContext, find_ci_child, is_known_save_dir_name,
    is_rollup_save_dir_name, is_safe_save_directory, normalize_nfc,
};
use threads64::ThreadSlot64;
pub use wide::is_wide_image_error;

/// Whether the in-process Wine server has been started in this process.
pub fn server_started() -> bool {
    adv_wineserver::started()
}

/// Invalidates cached server directory listings after host-side prefix edits.
pub fn notify_names_changed() {
    adv_wineserver::names_changed();
}

use adv_drv::user::project;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use adv_abi::Registry;
use adv_cpu::{Cpu, backend::Guest};
use adv_device::surface::SurfaceStore;
use adv_machine::amd64::{Machine64, Placement, Stop64};
use adv_machine::{HostFn, Machine, RunResult, SliceResult, layout::PARK_ADDR};
use adv_nt::dispatch::amd64::NtCtx;
use adv_nt::process::amd64::{Process64, Thread64};
use adv_nt::server::{Connection, Progress, Time};
use adv_nt::{params::Startup, process};
use adv_sync::WakeEvent;
use adv_unix::{Elf64Session, elf64_session::Elf64Thread};
use adv_wineserver::{Clock, PrefixArch, Server, State};

/// What a session starts.
pub struct Config<'a> {
    /// Wine installation with `lib/wine/i386-windows`, `i386-unix`,
    /// `share/wine/nls` and optional `x86_64-windows` modules.
    pub dist: &'a Path,
    /// The player's prefix, which every game shares as one Windows user's
    /// machine, and the server's runtime files.
    pub prefix: &'a Path,
    /// Drive C:, where the player finds what games write outside their
    /// directory; the prefix's `drive_c` when none.
    pub drive: Option<&'a Path>,
    /// The LCID of the system and user locales, which set the ANSI code page.
    pub locale: u32,
    /// Host font directories as `;`-separated NT Unix paths. [`HOST_FONTS`]
    /// selects the portable backend's full system discovery; empty isolates
    /// the session to fonts installed in its prefix and Wine distribution.
    pub fonts: &'a str,
    /// The program on the host whose directory becomes the program drive.
    /// None when a [`Program`] runs without one, as an installer from a disc.
    pub exe: Option<&'a Path>,
    pub width: u32,
    pub height: u32,
    pub jit: bool,
    /// Wine's debug channels, as in `WINEDEBUG`.
    pub debug: &'a str,
    /// Where the guest's standard output goes.
    pub stdout: Option<RawFd>,
}

/// User settings applied before process startup, independent of the shell.
#[derive(Default)]
pub struct SessionOptions {
    pub fonts: crate::FontOverrides,
    pub font_files: Vec<PathBuf>,
    pub cdroms: Vec<(char, PathBuf)>,
    pub install_dir: Option<PathBuf>,
    /// The command line after the game executable when it starts normally.
    pub main_arguments: String,
    /// Started instead of [`Config::exe`], on the same drives and prefix.
    pub program: Option<Program>,
    /// Host files the guest reads with these contents instead; the files
    /// themselves stay unchanged.
    pub replacements: Vec<(PathBuf, Vec<u8>)>,
    /// Supplies the bytes of a game folder whose files are on a server.
    pub network: Option<std::sync::Arc<adv_nt::file::network::Store>>,
    /// The Windows its programs see (WINE-SES-4, WINE-SES-5).
    pub profile: adv_nt::profile::Profile,
    /// The SoundFont that plays MIDI; none plays the bundled bank.
    pub sound_bank: Option<PathBuf>,
    /// A Wine Mono package, or a folder of `wine-mono-*` packages, that .NET
    /// programs run on instead of the prefix's and the distribution's.
    pub mono_dir: Option<PathBuf>,
}

/// A program a session starts in place of its game: a tool in the program
/// folder, a disc's setup or a Wine program. Like Explorer, it starts in its
/// image's directory unless `directory` names another.
#[derive(Clone, Debug)]
pub struct Program {
    pub image: Image,
    /// The command line after the quoted image path.
    pub arguments: String,
    /// A DOS directory, relative to the program directory unless absolute.
    pub directory: Option<String>,
    /// Receives standard output and error; none leaves the standard
    /// handles empty, as for a game.
    pub output: Option<RawFd>,
    /// Standard input, with output only; none reads nothing.
    pub input: Option<RawFd>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Image {
    /// A DOS path on the session's drives; relative paths start at the
    /// program directory.
    Guest(String),
    /// A host file. Inside the program folder or drive C: it keeps that path;
    /// elsewhere its directory takes the next free drive letter.
    Host(PathBuf),
}

impl Program {
    pub fn new(image: Image) -> Self {
        Self {
            image,
            arguments: String::new(),
            directory: None,
            output: None,
            input: None,
        }
    }
}

/// Where a run of the session stopped.
#[derive(Debug)]
pub enum Stop {
    Exited(u32),
    /// The time given to the run passed.
    Paused,
    Failed(String),
}

/// A native PE32+ entry, with the process and its first thread registered
/// on the unified server. Unix objects are loaded before installing FS.
pub struct Session64 {
    pub machine: Machine64,
    pub process: Process64,
    pub thread: Thread64,
    pub elf: Elf64Session,
    pub tls: Elf64Thread,
    fronts: fronts64::Fronts,
    workers: fronts64::Workers,
    saves: Option<fronts64::Saves>,
    threads: Vec<ThreadSlot64>,
    current: usize,
    live: Rc<Cell<usize>>,
    wake: WakeEvent,
    shared_data: adv_nt::kuser::SharedData64,
    wall_anchor: Option<(Instant, u64)>,
    exit: adv_cpu::GuestVa,
    dispatcher: adv_cpu::GuestVa,
    finished: Option<u32>,
    failed: Option<String>,
    callbacks: Vec<u64>,
    reschedule: bool,
    /// Whether the host's own events end a run, as they do once it has started.
    interruptible: bool,
    /// The frame whose presentation ends the run.
    pause_at: Option<u64>,
    host: Host64,
    shared: Shared,
    mixed: Option<Mixed>,
    family_slice: bool,
    suspended: bool,
    time_skip: Option<std::sync::Arc<dyn Fn(bool) -> bool + Send + Sync>>,
    held_input: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    idle_until: Option<Option<u64>>,
    /// The polling round of its threads (PROC-CLOCK-7).
    round: polling64::Round,
    image_observer: Option<ImageObserver64>,
    text: probes64::Text,
    audio_pump_us: Option<u64>,
    audio_wake_gen: u64,
    non_audio_pump_us: Option<u64>,
    non_audio_wake_gen: u64,
    pub processes_spawned: u32,
    root: Option<Box<NativeRoot>>,
}

struct NativeRoot {
    settings: Settings,
    fonts: fonts::Fonts,
    system: locale::SystemState,
    _lease: host::Lease,
}

impl Drop for Session64 {
    fn drop(&mut self) {
        if let Some(root) = &mut self.root {
            // The last native thread already closed its Wine channel. Restore
            // both sets of registry values over the host's temporary connection.
            root.system.saved.append(&mut root.fonts.saved);
            if let Err(error) = root
                .system
                .restore(&self.shared, &mut self.host.services.clock)
            {
                eprintln!("{error}");
            }
        }
    }
}

fn service_env(owner: &mut Machine<Cpu>, context: u32) -> adv_machine::Env<'_> {
    adv_machine::Env {
        context,
        cpu: &mut owner.cpu,
        sys: &mut owner.sys,
        ext: &mut owner.ext,
        thunk: 0,
    }
}

/// The host services of an AMD64 thread's system calls.
fn nt(owner: &mut Host64, context: u32) -> NtCtx<'_> {
    NtCtx {
        context,
        services: &mut owner.services,
        ext: &mut owner.ext,
    }
}

enum FrameExit64 {
    Returned,
    Terminated(u32),
    Paused,
}

impl Session64 {
    pub fn missing_dotnet_runtime(&self, exit_code: Option<u32>) -> bool {
        let counts = self
            .host
            .ext
            .get::<Rc<RefCell<adv_nt::unix::WineLogCounts>>>();
        has_missing_dotnet_log(&counts.borrow())
            || (matches!(exit_code, Some(u32::MAX | 0xc000_0135))
                && self
                    .process
                    .images
                    .view(self.process.image_base)
                    .is_some_and(|v| v.il_only)
                && !self
                    .host
                    .ext
                    .get::<adv_nt::file::volume::Mounts>()
                    .mono_runtime()
                    .is_some_and(|root| root.join("bin/libmono-2.0-x86_64.dll").is_file()))
    }

    pub fn observed_entries(&mut self) -> Vec<(u64, u32)> {
        self.machine.observed_entries()
    }

    pub fn warm_entries(&mut self, entries: &[u64]) -> usize {
        self.machine.warm_entries(entries)
    }

    fn refresh_time_at(&mut self, at: Instant) -> Result<(), String> {
        let clock = &mut self.host.services.clock;
        let now = if clock.is_virtual() {
            Time::now(clock)
        } else {
            let unix = match self.wall_anchor {
                Some((anchor_at, anchor_unix))
                    if at
                        .checked_duration_since(anchor_at)
                        .is_some_and(|d| d.as_millis() < 50) =>
                {
                    anchor_unix + at.duration_since(anchor_at).as_micros() as u64 * 10
                }
                _ => {
                    let unix = clock.system_time() - adv_machine::clock::UNIX_EPOCH_SYSTEM_TIME;
                    self.wall_anchor = Some((at, unix));
                    unix
                }
            };
            Time {
                monotonic: clock.now_us() * 10,
                unix,
            }
        };
        self.shared_data
            .refresh(&mut self.machine.vm, now)
            .map_err(|e| format!("KUSER_SHARED_DATA: {e:?}"))
    }

    fn deadline(&self) -> Option<Instant> {
        self.machine
            .execution_budget()
            .and_then(|budget| Instant::now().checked_add(budget))
    }

    fn terminate(&mut self, code: u32) -> Result<(), String> {
        let mut request = adv_nt::protocol::TerminateProcessRequest {
            handle: u32::MAX,
            exit_code: code as i32,
            ..Default::default()
        };
        let mut env = nt(&mut self.host, self.current as u32);
        adv_nt::server::set_time(&mut env);
        let (reply, _) = adv_nt::server::request(&mut env, &mut request, &[], &mut [])
            .map_err(|e| format!("terminate_process: {e:?}"))?;
        if reply.header.error != 0 {
            return Err(format!("terminate_process: {:#x}", reply.header.error));
        }
        self.finish_process(code)
    }

    /// Run until the next presented frame at the latest.
    pub fn run_ui(&mut self) -> Stop {
        self.pause_at = Some(self.frames_presented() + 1);
        let stop = self.run();
        self.pause_at = None;
        stop
    }

    pub fn run(&mut self) -> Stop {
        let deadline = self.deadline();
        let stop = if self.mixed.is_some() {
            self.run_mixed(deadline)
        } else {
            let result = self.run_one(deadline);
            if !self.host.ext.get::<process::Children>().pending.is_empty() {
                self.run_mixed(deadline)
            } else {
                result
            }
        };
        self.checkpoint_saves();
        stop
    }

    fn run_one(&mut self, deadline: Option<Instant>) -> Stop {
        if let Some(error) = &self.failed {
            return Stop::Failed(error.clone());
        }
        if let Some(code) = self.finished {
            return Stop::Exited(code);
        }
        self.wake.take_interrupt();
        let result = self.run_frame(deadline);
        let code = match result {
            Ok(FrameExit64::Returned) => self.machine.state.regs[0] as u32,
            Ok(FrameExit64::Terminated(code)) => return Stop::Exited(code),
            Ok(FrameExit64::Paused) => return Stop::Paused,
            Err(error) => return self.fail_process(error),
        };
        match self.terminate(code) {
            Ok(()) => Stop::Exited(code),
            Err(error) => self.fail_process(error),
        }
    }
}

/// The journal's writes, unless its caller has them all from the `last` revision.
fn clone_journal(
    journal: &adv_nt::journal::SharedJournal,
    context: &saves::SaveTrackingContext,
    last: &Cell<u64>,
) -> Option<saves::PendingSaves> {
    let journal = journal.borrow();
    let mapped = journal.mapped_candidates.iter().any(|c| c.mapped_rw);
    if journal.revision == 0 || (!mapped && journal.revision == last.get()) {
        return None;
    }
    last.set(journal.revision);
    Some(saves::PendingSaves {
        journal: journal.clone(),
        context: context.clone(),
    })
}

/// Take the latest presented frame of `machine` into its presenter.
fn capture(machine: &mut Machine<Cpu>) -> Result<(), String> {
    #[cfg(feature = "gpu")]
    {
        capture_ext(&mut machine.ext)
    }
    #[cfg(not(feature = "gpu"))]
    {
        let memory = crate::graphics::guest_memory(&mut machine.cpu);
        machine
            .ext
            .get_mut::<SurfaceStore>()
            .capture_latest(&memory)
            .map(|_| ())
    }
}

#[cfg(feature = "gpu")]
fn capture_ext(ext: &mut adv_machine::Ext) -> Result<(), String> {
    if ext.get::<SurfaceStore>().stats.presentations == 0 {
        return Ok(());
    }
    let waker = ext.try_get::<adv_device::frame::Waker>();
    let receiver = waker.ok_or("the session has no display")?.capture();
    let frame = receiver
        .recv_timeout(Duration::from_secs(10))
        .map_err(|e| format!("capture: {e}"))??;
    let surfaces = ext.get_mut::<SurfaceStore>();
    adv_device::surface::Presenter::present(
        &mut surfaces.presenter,
        adv_device::surface::FrameView {
            width: frame.width,
            height: frame.height,
            pitch: frame.width * 4,
            bgra: &frame.bgra,
            serial: frame.serial,
        },
    )?;
    Ok(())
}

/// Host observations of the session's execution and idle waits.
#[derive(Default)]
pub struct ControlMetrics {
    pub idle_waits: u64,
    pub wait_time: Duration,
    pub run_time: Duration,
}

/// A projected dialog temporarily takes input from the last process to
/// present a window. Its owner need not draw a frame or exit (WINE-UI-7).
#[derive(Clone, Copy)]
struct Foreground {
    presenter: i32,
    dialog: Option<i32>,
}

impl Foreground {
    fn id(self) -> i32 {
        self.dialog.unwrap_or(self.presenter)
    }

    fn after_slice(mut self, id: i32, presented: bool, dialog: bool) -> Self {
        if presented {
            self.presenter = id;
        }
        if self.dialog.is_none() || self.dialog == Some(id) {
            self.dialog = dialog.then_some(id);
        }
        self
    }

    fn after_exit(mut self, id: i32, next: i32) -> Self {
        if self.presenter == id {
            self.presenter = next;
        }
        if self.dialog == Some(id) {
            self.dialog = None;
        }
        self
    }
}

pub struct Session {
    pub machine: Machine<Cpu>,
    mixed: Option<Mixed>,
    /// The original guest PID, independent of which window is in front.
    pub main_process: u32,
    pub failed_process: Option<u32>,
    pub processes_spawned: u32,
    pub stub_gaps: Rc<RefCell<adv_nt::exception::StubGaps>>,
    pub wine_logs: Rc<RefCell<adv_nt::unix::WineLogCounts>>,
    links: Rc<RefCell<adv_nt::unix::Links>>,
    wide_child: wide::Refused,
    /// The frames presented when a 64-bit child was first refused.
    wide_child_at: Option<u64>,
    write_journal: Option<adv_nt::journal::SharedJournal>,
    save_context: Option<saves::SaveTrackingContext>,
    last_snapshot_revision: Cell<u64>,
    pub milestones: std::sync::Arc<adv_device::Milestones>,
    // Retires clients after the active machine releases its connection.
    _lease: host::Lease,
    wake: WakeEvent,
    audio: adv_device::AudioControl,
    metrics: ControlMetrics,
    shared: Shared,
    settings: Settings,
    fonts: fonts::Fonts,
    system: locale::SystemState,
    finished: Option<u32>,
    idle: BTreeMap<i32, Option<u64>>,
    standing: Standing,
    foreground: Foreground,
    schedule_cursor: i32,
    next_process: Option<i32>,
    delivered: u64,
    retired_debug: [u64; 8],
    retired_boundaries: adv_nt::counters::Boundaries,
    /// The unresolved font families of processes that exited.
    retired_fonts: std::collections::BTreeSet<String>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // A mixed family's root may have disconnected before its children.
        if self.mixed.is_some() {
            self.system.saved.append(&mut self.fonts.saved);
        }
        if let Err(error) = self
            .system
            .restore(&self.shared, &mut self.machine.sys.clock)
        {
            eprintln!("{error}");
        }
        if let Err(error) = self.fonts.restore(&mut self.machine) {
            eprintln!("{error}");
        }
        // A player's SoundFont can be large; do not hold it between games.
        adv_device::midi::set_bank(None);
    }
}

struct Settings {
    time_skip: Option<std::sync::Arc<dyn Fn(bool) -> bool + Send + Sync>>,
    held_input: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    /// The started image on the host, when it has one.
    exe: Option<PathBuf>,
    dist: PathBuf,
    prefix: PathBuf,
    drive: PathBuf,
    locale: u32,
    profile: adv_nt::profile::Profile,
    fonts: String,
    debug: String,
    width: u32,
    height: u32,
    jit: bool,
    ntdll: Vec<u8>,
    apisets: Vec<u8>,
    /// The exports the family maps with NOP hot-patch slack (WINE-SRC-6).
    hotpatch: adv_nt::hotpatch::Choice,
}

/// Wine's Unix side, then the graphics fronts and the user driver.
struct Resolver(Registry);

impl adv_machine::Resolver for Resolver {
    fn host_fn(&self, module: &str, name: &str) -> Option<HostFn> {
        wide::host_fn(module, name)
            .or_else(|| adv_unix::Platform.host_fn(module, name))
            .or_else(|| adv_drv::codec::host_fn(module, name))
            .or_else(|| self.0.get(module, name))
    }
    fn provides(&self, module: &str) -> bool {
        adv_unix::Platform.provides(module) || self.0.provides(module)
    }
}

/// The guest's clocks, as the client last showed them to the server.
struct GuestClock(Cell<Time>);

impl Clock for GuestClock {
    fn monotonic(&self) -> u64 {
        self.0.get().monotonic
    }
    fn unix(&self) -> u64 {
        self.0.get().unix
    }
}

struct Driver {
    server: Server,
    clock: GuestClock,
    parked: BTreeMap<i32, Machine<Cpu>>,
    peers: family::Peers,
    signals: Vec<(i32, i32, i32)>,
    generation: u64,
    deadline: Option<Instant>,
    guest_deadline: Option<u64>,
    input: u64,
    mounts: adv_nt::file::volume::Mounts,
    #[cfg(test)]
    resumes: usize,
}

/// The server, which the session's processes share.
#[derive(Clone)]
struct Shared {
    driver: Rc<RefCell<Driver>>,
    id: Rc<Cell<i32>>,
}

struct Trace<'a, 'b> {
    active: i32,
    cpu: Option<&'a mut dyn Guest>,
    parked: &'b mut BTreeMap<i32, Machine<Cpu>>,
    peers: &'b mut family::Peers,
    signals: &'b mut Vec<(i32, i32, i32)>,
    mounts: &'b adv_nt::file::volume::Mounts,
    touched_other: bool,
}
impl adv_wineserver::Tracing for Trace<'_, '_> {
    fn read_file(
        &mut self,
        fd: i32,
        offset: u64,
        bytes: &mut [u8],
    ) -> Option<std::io::Result<usize>> {
        self.mounts
            .reader(fd)
            .map(|reader| reader.and_then(|reader| reader.read_at(offset, bytes)))
    }
    fn signal(&mut self, pid: i32, tid: i32, sig: i32) -> bool {
        self.signals.push((pid, tid, sig));
        true
    }
    fn read_memory(&mut self, pid: i32, address: u64, bytes: &mut [u8]) -> u32 {
        self.transfer(pid, address, family::Transfer::Read(bytes))
    }
    fn write_memory(&mut self, pid: i32, address: u64, bytes: &[u8]) -> u32 {
        self.transfer(pid, address, family::Transfer::Write(bytes))
    }
}

impl Trace<'_, '_> {
    fn transfer(&mut self, pid: i32, address: u64, transfer: family::Transfer<'_>) -> u32 {
        if transfer.len() > 64 * 1024 * 1024 {
            return 0xc000_000d;
        }
        if pid == self.active {
            return match self.cpu.as_deref_mut() {
                Some(cpu) => transfer.i386(cpu, address),
                None => 0xc000_000b,
            };
        }
        self.touched_other = true;
        if let Some(machine) = self.parked.get_mut(&pid) {
            return transfer.i386(&mut machine.cpu, address);
        }
        self.peers.transfer(pid, address, transfer)
    }
}
/// Monotonic `Instant` derived from the AArch64 virtual counter anchored once
/// per process, avoiding libc clock calls on `Shared::step` fast-path checks.
#[inline]
pub(super) fn fast_instant_now() -> Instant {
    #[cfg(target_arch = "aarch64")]
    {
        struct Anchor {
            instant: Instant,
            ticks: u64,
            mult: u64,
            shift: u32,
        }
        static ANCHOR: std::sync::OnceLock<Anchor> = std::sync::OnceLock::new();
        let anchor = ANCHOR.get_or_init(|| {
            let hz = adv_cpu::backend::host_tick_hz();
            let mut shift = 64u32;
            let mult = loop {
                let m = (1_000_000_000u128 << shift).div_ceil(u128::from(hz));
                if let Ok(m) = u64::try_from(m) {
                    break m;
                }
                shift -= 1;
            };
            // Sample counter before `Instant::now()` so `fast_instant_now()`
            // never trails a real `Instant::now()` taken just before it.
            let ticks = adv_cpu::backend::host_ticks();
            let instant = Instant::now();
            Anchor {
                instant,
                ticks,
                mult,
                shift,
            }
        });
        let dt = adv_cpu::backend::host_ticks().wrapping_sub(anchor.ticks);
        let ns = ((u128::from(dt) * u128::from(anchor.mult)) >> anchor.shift) as u64;
        anchor.instant + Duration::from_nanos(ns)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        Instant::now()
    }
}

impl Shared {
    fn step(&mut self, time: Time, cpu: Option<&mut dyn Guest>) {
        let mut driver = self.driver.borrow_mut();
        // spec: SRV-EVENT-2
        if matches!(driver.server.state(), State::Waiting(delay) if delay != Some(Duration::ZERO))
            && driver.input == driver.server.input_generation()
            && driver
                .guest_deadline
                .is_none_or(|deadline| time.monotonic < deadline)
            && driver.deadline.is_none_or(|deadline| {
                deadline.saturating_duration_since(fast_instant_now()) > Duration::from_micros(10)
                    || deadline > Instant::now()
            })
            && !driver.server.kernel_ready()
        {
            return;
        }
        #[cfg(test)]
        {
            driver.resumes += 1;
        }
        let Driver {
            server,
            clock,
            parked,
            peers,
            signals,
            generation,
            deadline,
            guest_deadline,
            mounts,
            input,
            ..
        } = &mut *driver;
        clock.0.set(time);
        let mut trace = Trace {
            active: self.id.get(),
            cpu,
            parked,
            peers,
            signals,
            mounts,
            touched_other: false,
        };
        let state = server.step_with_tracing(clock, &mut trace);
        if trace.touched_other
            && let Some(cpu) = trace.cpu
        {
            let _ = cpu.attach_memory();
        }
        *input = server.input_generation();
        *generation += 1;
        *guest_deadline = match state {
            State::Waiting(Some(delay)) => {
                Some(time.monotonic.saturating_add(delay.as_nanos() as u64 / 100))
            }
            _ => None,
        };
        *deadline = match state {
            State::Waiting(Some(delay)) => Some(Instant::now() + delay),
            _ => None,
        };
    }
    fn process(&self) -> Self {
        Self {
            driver: self.driver.clone(),
            id: Rc::new(Cell::new(0)),
        }
    }
}
impl Progress for Shared {
    fn query_memory(
        &mut self,
        pid: u32,
        address: u64,
    ) -> Option<Result<adv_nt::memory::amd64::BasicInformation64, u32>> {
        self.driver.borrow_mut().peers.query(pid, address)
    }
    fn change_memory(
        &mut self,
        pid: u32,
        change: &mut adv_nt::server::MemoryChange<'_>,
    ) -> Result<(), u32> {
        let mut driver = self.driver.borrow_mut();
        let Some(family::Task::Native(s)) = driver.peers.process(pid) else {
            return Err(adv_nt::status::NOT_SUPPORTED);
        };
        change(&mut s.process, &mut s.machine.vm)
    }
    fn interrupt_pending(&self) -> bool {
        !self.driver.borrow().signals.is_empty()
    }
    fn run_server(&mut self, time: Time) {
        self.step(time, None);
    }
    fn run_server_for(&mut self, time: Time, cpu: &mut dyn Guest) {
        self.step(time, Some(cpu));
    }
}

/// Where the prefix template is in a Wine installation; see
/// `tools/wine/prefix-template.sh`.
const TEMPLATE: &str = "share/hitode/prefix";
const MODULES: &str = "lib/wine/i386-windows";
const MODULES64: &str = "lib/wine/x86_64-windows";
const NLS: &str = "share/wine/nls";
const HIVES: [&str; 3] = ["system.reg", "user.reg", "userdef.reg"];
const NTDLL: &str = "lib/wine/i386-windows/ntdll.dll";
/// How long wineboot may take.
const BOOT: Duration = Duration::from_secs(120);

fn dist_arch(dist: &Path) -> PrefixArch {
    if dist.join(MODULES64).join("ntdll.dll").is_file() && dist.join(NTDLL).is_file() {
        PrefixArch::Win64
    } else {
        PrefixArch::Win32
    }
}

/// `name` in `dist`. A distribution can link its halves from other folders.
/// The prefix links the files there, which outlive the combined distribution.
fn dist_part(dist: &Path, name: &str) -> PathBuf {
    let path = dist.join(name);
    match (dist.canonicalize(), path.canonicalize()) {
        (Ok(root), Ok(real)) if real != root.join(name) => real,
        _ => path,
    }
}

fn prefix_arch(prefix: &Path) -> Result<PrefixArch, String> {
    use std::io::{BufRead, BufReader};
    let path = prefix.join("system.reg");
    let file = std::fs::File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.starts_with('[') {
            break;
        }
        if let Some(value) = line.strip_prefix("#arch=") {
            return match value {
                "win64" => Ok(PrefixArch::Win64),
                "win32" => Ok(PrefixArch::Win32),
                _ => Err(format!("unknown Wine prefix architecture {value}")),
            };
        }
    }
    // Wine treats an unmarked existing system hive as win32.
    Ok(PrefixArch::Win32)
}

/// Link `target` to `source`, retaining an existing matching link. A stale
/// link is replaced even when it dangles: mobile app bundles move on every
/// install, so links into the previous bundle no longer resolve. A change ends
/// the names revision: lookups cache by link path, so a drive relinked for the
/// next game must not answer from the last game's listing (WINE-SYS-15).
pub(super) fn link(source: &Path, target: &Path) -> Result<(), String> {
    if std::fs::read_link(target).is_ok_and(|existing| existing == source) {
        return Ok(());
    }
    adv_wineserver::names_changed();
    if target.symlink_metadata().is_ok() {
        std::fs::remove_file(target).map_err(|e| format!("{}: {e}", target.display()))?;
    } else if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    std::os::unix::fs::symlink(source, target).map_err(|e| format!("{}: {e}", target.display()))
}

/// Empty directories can disappear in transit, and an existing users tree
/// is never replaced by the template. Keep the directory named by TEMP
/// and TMP available without overwriting a player's files (WINE-SES-3).
fn ensure_user_temp(drive: &Path) -> Result<(), String> {
    let mut path = drive.to_owned();
    for part in ["users", "Player", "AppData", "Local", "Temp"] {
        if let Some(existing) = find_ci_child(&path, part) {
            if !existing.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                return Ok(());
            }
            path = existing;
        } else {
            path.push(part);
            std::fs::create_dir(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            adv_wineserver::names_changed();
        }
    }
    Ok(())
}

// Wine's server and POSIX byte-range locks are process-wide. Serialize
// startup with migration here and hold the directory lock until the server
// has acquired its own lock, including the gap after prefix provisioning.
static PREFIX_ACCESS: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct PrefixLock {
    directory: std::fs::File,
    _process: std::sync::MutexGuard<'static, ()>,
}

impl Drop for PrefixLock {
    fn drop(&mut self) {
        // A child another thread is spawning holds a copy of the descriptor
        // until it execs, which would keep the lock past the close.
        let _ = self.directory.unlock();
    }
}

fn prefix(
    config: &Config<'_>,
    owns_server: bool,
) -> Result<(PathBuf, PathBuf, PrefixLock), String> {
    let prefix = config.prefix.to_owned();
    let drive = config
        .drive
        .map_or_else(|| prefix.join("drive_c"), Path::to_owned);
    let template = config.dist.join(TEMPLATE);
    if !template.join("system.reg").is_file() {
        return Err(format!(
            "{} has no prefix template; see tools/wine/prefix-template.sh",
            config.dist.display()
        ));
    }
    if !owns_server {
        migration::upgrade(&prefix, config.drive, config.dist)?;
    }
    let process = PREFIX_ACCESS.lock().map_err(|e| e.to_string())?;
    // A different host may have started the server while we waited. Keep
    // the exclusion check and all prefix mutations under the same lock.
    if !owns_server && adv_wineserver::started() {
        return Err(adv_wineserver::Error::AlreadyStarted.to_string());
    }
    std::fs::create_dir_all(&prefix).map_err(|e| format!("{}: {e}", prefix.display()))?;
    let directory = std::fs::File::open(&prefix).map_err(|e| e.to_string())?;
    directory
        .try_lock()
        .map_err(|e| format!("{}: {e}", prefix.display()))?;
    let lock = PrefixLock {
        directory,
        _process: process,
    };
    // Hold Wine's first byte through provisioning. Closing any descriptor
    // for this file would drop our process's server lock, so never open it
    // for an existing binding. The directory stays locked through startup.
    let _server = if owns_server {
        None
    } else {
        Some(
            migration::server_lock(&prefix, &lock.directory)
                .map_err(|e| format!("{}: Wine server lock: {e}", prefix.display()))?,
        )
    };
    if prefix.join("system.reg").exists() {
        if prefix_arch(&prefix)? != PrefixArch::Win64 {
            return Err("expected a #arch=win64 Wine prefix".into());
        }
    } else {
        migration::create_hives(&template, &prefix)?;
    }
    std::fs::create_dir_all(&drive).map_err(|e| format!("{}: {e}", drive.display()))?;
    install_template(&template.join("drive_c"), &drive)?;
    ensure_user_temp(&drive)?;
    let windows = drive.join("windows");
    for directory in [
        windows.join("system32"),
        windows.join("syswow64"),
        windows.join("globalization/sorting"),
        prefix.join("dosdevices"),
    ] {
        std::fs::create_dir_all(&directory).map_err(|e| format!("{}: {e}", directory.display()))?;
    }
    match config.drive {
        Some(drive) => link(drive, &prefix.join("dosdevices/c:"))?,
        None => link(Path::new("../drive_c"), &prefix.join("dosdevices/c:"))?,
    }
    link_modules(config.dist, &windows)?;
    // The modules wine.inf installs as copies elsewhere in drive_c.
    let links = template.join("links.tsv");
    let links = std::fs::read_to_string(&links).map_err(|e| format!("{}: {e}", links.display()))?;
    let linked = link_template(config.dist, &drive, &links)?;
    retire_links(&prefix.join(TEMPLATE_LINKS), &drive, &linked)?;
    ensure_documents(&drive)?;
    super::dmsynth::ensure_gm_dls(&drive)?;
    Ok((prefix, drive, lock))
}

fn remove_module_link(target: &Path) -> Result<(), String> {
    if target.is_symlink() {
        adv_wineserver::names_changed();
        std::fs::remove_file(target).map_err(|e| format!("{}: {e}", target.display()))?;
    }
    Ok(())
}

fn link_module(source: &Path, target: &Path) -> Result<(), String> {
    if !cfg!(feature = "gpu")
        && [source, target].iter().any(|path| {
            path.file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("dxgi.dll"))
        })
    {
        return remove_module_link(target);
    }
    // Preserve regular files or directories (e.g. game-installed DLLs or host
    // builtins); only create or refresh Wine-managed symlinks.
    if target
        .symlink_metadata()
        .is_ok_and(|meta| !meta.file_type().is_symlink())
    {
        return Ok(());
    }
    link(source, target)
}

/// Where the drive's 32-bit programs find `path` of a template made for
/// win32, when that is not where 64-bit ones do.
fn wow64_path(path: &str) -> Option<String> {
    let (first, rest) = path.split_once('/').unwrap_or((path, ""));
    let below = |folder: &str| {
        Some(if rest.is_empty() {
            folder.to_owned()
        } else {
            format!("{folder}/{rest}")
        })
    };
    if first.eq_ignore_ascii_case("Program Files") {
        return below(adv_nt::file::volume::PROGRAM_FILES_X86);
    }
    let (second, rest) = rest.split_once('/').unwrap_or((rest, ""));
    if !first.eq_ignore_ascii_case("windows")
        || !second.eq_ignore_ascii_case("system32")
        || !adv_nt::file::volume::redirects_system32(&rest.replace('/', r"\"))
    {
        return None;
    }
    Some(if rest.is_empty() {
        format!("{first}/syswow64")
    } else {
        format!("{first}/syswow64/{rest}")
    })
}

/// Copy what the template's drive holds and `drive` does not. Another
/// distribution's template can add files to a drive that exists already.
fn install_template(template: &Path, drive: &Path) -> Result<(), String> {
    // Only a unified template already tells both views apart.
    let wide = template.join("windows/syswow64").is_dir();
    let mut folders = vec![String::new()];
    while let Some(folder) = folders.pop() {
        let from = template.join(&folder);
        let Ok(entries) = std::fs::read_dir(&from) else {
            continue;
        };
        let target = (!wide)
            .then(|| wow64_path(&folder))
            .flatten()
            .unwrap_or_else(|| folder.clone());
        // Match the names Windows matches, on hosts that tell case apart.
        let mut directory = drive.to_owned();
        for part in target.split('/').filter(|part| !part.is_empty()) {
            directory = find_ci_child(&directory, part).unwrap_or_else(|| directory.join(part));
            if !directory.is_dir() {
                std::fs::create_dir_all(&directory)
                    .map_err(|e| format!("{}: {e}", directory.display()))?;
                adv_wineserver::names_changed();
            }
        }
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            let name = name.to_str().ok_or("template file name")?;
            if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                // A profile belongs to the player once it exists.
                if folder.is_empty()
                    && name.eq_ignore_ascii_case("users")
                    && find_ci_child(drive, name).is_some()
                {
                    continue;
                }
                folders.push(if folder.is_empty() {
                    name.to_owned()
                } else {
                    format!("{folder}/{name}")
                });
            } else if directory.join(name).symlink_metadata().is_err()
                && find_ci_child(&directory, name).is_none()
            {
                let target = directory.join(name);
                std::fs::copy(entry.path(), &target)
                    .map_err(|e| format!("{}: {e}", target.display()))?;
                adv_wineserver::names_changed();
            }
        }
    }
    Ok(())
}

/// The links of the last template, relative to drive C:, one per line.
const TEMPLATE_LINKS: &str = ".hitode-links";

/// Remove the links an earlier distribution's template made and the current
/// one does not, and record the current ones.
fn retire_links(record: &Path, drive: &Path, linked: &BTreeSet<String>) -> Result<(), String> {
    let text = linked
        .iter()
        .flat_map(|path| [path.as_str(), "\n"])
        .collect::<String>();
    let before = std::fs::read_to_string(record).unwrap_or_default();
    if before == text {
        return Ok(());
    }
    for path in before.lines().filter(|path| !linked.contains(*path)) {
        if path.split('/').all(|part| !matches!(part, "" | "." | "..")) {
            remove_module_link(&drive.join(path))?;
        }
    }
    std::fs::write(record, text).map_err(|e| format!("{}: {e}", record.display()))
}

/// Link the modules `links` names and return where.
fn link_template(dist: &Path, drive: &Path, links: &str) -> Result<BTreeSet<String>, String> {
    let (narrow, native) = (dist_part(dist, MODULES), dist_part(dist, MODULES64));
    let mut linked = BTreeSet::new();
    let mut place = |source: &Path, path: &str| {
        let target = drive.join(path);
        // Preserve a case-insensitive regular file match on case-sensitive FS.
        if target.symlink_metadata().is_err()
            && let (Some(parent), Some(name)) =
                (target.parent(), target.file_name().and_then(|n| n.to_str()))
            && let Some(existing) = find_ci_child(parent, name)
            && existing
                .symlink_metadata()
                .is_ok_and(|meta| !meta.file_type().is_symlink())
        {
            return Ok(());
        }
        linked.insert(path.to_owned());
        link_module(source, &target)
    };
    for line in links.lines() {
        let invalid = || format!("links.tsv: {line}");
        let (path, module) = line.split_once('\t').ok_or_else(invalid)?;
        let path = path.strip_prefix("drive_c/").ok_or_else(invalid)?;
        let (directory, name) = match module.split_once('/') {
            Some(("x86_64-windows", name)) => (&native, name),
            Some(("i386-windows", name)) => (&narrow, name),
            None => (&narrow, module),
            _ => return Err(invalid()),
        };
        if matches!(name, "" | ".")
            || name.contains("..")
            || name.contains(['/', '\\', '\t'])
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(invalid());
        }
        let source = directory.join(name);
        // An unqualified entry comes from a win32 template, whose system and
        // program folders are those that 32-bit programs see.
        if module == name
            && let Some(wow) = wow64_path(path)
        {
            place(&source, &wow)?;
            let native = native.join(name);
            if native.is_file() {
                place(&native, path)?;
            } else {
                remove_module_link(&drive.join(path))?;
            }
        } else {
            place(&source, path)?;
        }
    }
    Ok(linked)
}

/// Whether a prefix link leads into the system folders of a distribution.
fn is_dist_link(target: &Path) -> bool {
    target.parent().is_some_and(|folder| {
        [MODULES, MODULES64, NLS]
            .iter()
            .any(|name| folder.ends_with(name))
    })
}

/// Link both system folders to `dist` and drop the links to modules that it
/// does not have, such as all 64-bit ones when it has only the i386 half.
/// Regular (non-symlink) files installed by games or host builtins are left
/// untouched.
fn link_modules(dist: &Path, windows: &Path) -> Result<(), String> {
    let mut wanted = [BTreeSet::new(), BTreeSet::new()];
    let folders = ["system32", "syswow64"];
    // Collect existing non-symlink filenames (lowercased) so we never shadow a
    // game-installed regular DLL with a differently cased Wine symlink.
    let mut preserved = [
        std::collections::HashSet::new(),
        std::collections::HashSet::new(),
    ];
    for (view, folder) in folders.iter().enumerate() {
        let folder = windows.join(folder);
        let entries =
            std::fs::read_dir(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            if !entry.file_type().map_err(|e| e.to_string())?.is_symlink() {
                preserved[view].insert(entry.file_name().to_string_lossy().to_ascii_lowercase());
            }
        }
    }
    let mut sources = vec![(MODULES, 1), (NLS, 0), (NLS, 1)];
    if dist_arch(dist) == PrefixArch::Win64 {
        sources.push((MODULES64, 0));
    }
    for (directory, view) in sources {
        let directory = dist_part(dist, directory);
        let entries =
            std::fs::read_dir(&directory).map_err(|e| format!("{}: {e}", directory.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry.file_name();
            let source = directory.join(&name);
            if name == "sortdefault.nls" {
                if view == 0 {
                    link_module(&source, &windows.join("globalization/sorting").join(name))?;
                }
                continue;
            }
            if preserved[view].contains(&name.to_string_lossy().to_ascii_lowercase()) {
                continue;
            }
            link_module(&source, &windows.join(folders[view]).join(&name))?;
            wanted[view].insert(name);
        }
    }
    // The i386 media fronts replace their public DLLs with regular files.
    // Refresh the links to Wine's originals, including missing links on a
    // drive where the front is already installed.
    let i386_modules = dist_part(dist, MODULES);
    for (original, module) in super::xaudio2::ORIGINALS
        .into_iter()
        .zip(adv_dx::xaudio2::MODULES)
        .chain([(super::video::ORIGINAL_MF, super::video::MF)])
    {
        let target = windows.join(folders[1]).join(original);
        let managed = match std::fs::read_link(&target) {
            Ok(existing) => is_dist_link(&existing),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && preserved[1].contains(module) => {
                // A game-installed DLL can have the same name. Only repair
                // the missing companion of a Wine builtin.
                use std::os::unix::fs::FileExt;
                let mut marker = [0; 17];
                std::fs::File::open(target.with_file_name(module))
                    .and_then(|file| file.read_exact_at(&mut marker, 0x40))
                    .is_ok()
                    && &marker == b"Wine builtin DLL\0"
            }
            Err(_) => false,
        };
        let source = i386_modules.join(module);
        if managed && source.is_file() {
            link_module(&source, &target)?;
            wanted[1].insert(std::ffi::OsString::from(original));
        }
    }
    for (folder, wanted) in folders.iter().zip(wanted) {
        let folder = windows.join(folder);
        let entries =
            std::fs::read_dir(&folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            if !wanted.contains(&entry.file_name())
                && std::fs::read_link(entry.path()).is_ok_and(|target| is_dist_link(&target))
            {
                remove_module_link(&entry.path())?;
            }
        }
    }
    Ok(())
}

/// SHGetFolderPath(CSIDL_PERSONAL) checks that the folder exists. The
/// template can lose empty directories, and an existing users tree is
/// preserved on refresh. Never traverse a link into another profile.
fn ensure_documents(drive: &Path) -> Result<(), String> {
    let mut path = drive.to_owned();
    for part in ["users", "Player", "Documents"] {
        if let Some(existing) = find_ci_child(&path, part) {
            if !existing.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                return Ok(());
            }
            path = existing;
        } else {
            path.push(part);
            std::fs::create_dir(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            adv_wineserver::names_changed();
        }
    }
    Ok(())
}

/// A machine for one of the session's processes, with the graphics fronts
/// and the user driver installed.
fn new_machine(
    config: &Config<'_>,
    drive: &Path,
    clock: adv_machine::Clock,
    wake: &WakeEvent,
    audio: &adv_device::AudioControl,
    pid: u32,
) -> Result<Machine<Cpu>, String> {
    let mut registry = Registry::default();
    super::register(&mut registry);
    let cpu = Cpu::new(PARK_ADDR, config.jit).map_err(|e| e.to_string())?;
    let mut machine = Machine::new(cpu, Resolver(registry), clock).map_err(|e| e.to_string())?;
    // DirectSound partitions sources and notifications by PID at install time (PROC-DEV-2).
    machine.sys.set_process_identity(pid)?;
    machine
        .cpu
        .set_waker(wake.clone())
        .map_err(|e| e.to_string())?;
    // A program may compute without waiting for as long as it likes, as on
    // the built-in stack; the backend's default watchdog is for tests.
    machine.set_execution_budget(None);
    machine.sys.poll_wake = Some(wake.clone());
    adv_unix::install(&mut machine);
    Session::install_codec_kernels(&mut machine, adv_drv::codec::Mode::Native);
    machine.ext.insert(audio.clone());
    adv_drv::media::set_wake(&mut machine.ext, wake.clone());
    super::install(&mut machine, drive, config.width, config.height)?;
    // Sessions replace this with their configured fonts; booting needs none
    // and must not wait for system discovery.
    super::fonts::install(
        &mut machine,
        adv_device::text::Text::with_font_directories(&[]),
        config.locale,
        Default::default(),
    );
    Ok(machine)
}

/// Pure 64-bit host state for a Win64 process — allocates zero 32-bit `Cpu`,
/// zero 32-bit guest RAM, and zero `Machine<Cpu>`.
fn new_host64(
    config: &Config<'_>,
    clock: adv_machine::Clock,
    wake: &WakeEvent,
    audio: &adv_device::AudioControl,
    pid: u32,
) -> Result<Host64, String> {
    let mut registry = Registry::default();
    super::register(&mut registry);
    let mut services = adv_machine::Services::with_pid(clock, pid);
    services.poll_wake = Some(wake.clone());
    let mut ext = adv_machine::Ext::default();
    adv_drv::codec::install(&mut ext, adv_drv::codec::Mode::Native);
    ext.insert(audio.clone());
    adv_drv::media::set_wake(&mut ext, wake.clone());
    super::install64(&mut services, &mut ext, config.width, config.height)?;
    super::fonts::install_ext(
        &mut ext,
        adv_device::text::Text::with_font_directories(&[]),
        config.locale,
        Default::default(),
    );
    Ok(Host64 {
        services,
        ext,
        registry,
        thunks: Default::default(),
    })
}

#[cfg(feature = "gpu")]
fn attach_gpu64(
    ext: &mut adv_machine::Ext,
    background: adv_sync::background::LocalSender,
    gpu: adv_device::gpu::Gpu,
    wake: WakeEvent,
) -> Result<(), String> {
    ext.get_mut::<SurfaceStore>()
        .set_deferred_presentation(true)?;
    let modern = gpu.fork_front().map_err(|error| error.to_string())?;
    adv_dx::d3d9::set_gpu(ext, gpu)?;
    adv_dx::d3d9::set_background(ext, background, wake.clone());
    adv_dx::d3d11::configure_gpu_ext(
        ext,
        modern,
        adv_dx::d3d11::caps::Coverage::production(),
        wake,
    );
    Ok(())
}

/// What every process of the session starts with but its program.
const ENVIRONMENT: &[(&str, &str)] = &[("SystemDrive", "C:"), ("SystemRoot", r"C:\windows")];

/// The locale whose ANSI code page is `codepage`: ja-JP for 932, zh-CN for
/// 936, zh-TW for 950, en-US otherwise.
pub fn locale(codepage: u32) -> u32 {
    match codepage {
        932 => 0x411,
        936 => 0x804,
        950 => 0x404,
        _ => 0x409,
    }
}
/// Default host roots, selecting the portable backend's system discovery.
#[cfg(target_os = "macos")]
pub const HOST_FONTS: &str = r"\??\unix\System\Library\Fonts"; // privacy: allow the system font directory
#[cfg(target_os = "ios")]
pub const HOST_FONTS: &str = r"\??\unix\System\Library\Fonts\Core;\??\unix\System\Library\Fonts\CoreAddition;\??\unix\System\Library\Fonts\LanguageSupport"; // privacy: allow system font directories
#[cfg(target_os = "android")]
pub const HOST_FONTS: &str = r"\??\unix\system\fonts"; // privacy: allow the system font directory
const WINEBOOT: &str = r"C:\windows\system32\wineboot.exe";

/// Run `machine` until it exits or `until` passes. While every context
/// waits, it serves the host with `serve`: finished GPU work, then the
/// earliest deadline or a wake.
fn run(
    machine: &mut Machine<Cpu>,
    wake: &WakeEvent,
    until: Instant,
    serve: fn(&mut Machine<Cpu>) -> Result<bool, String>,
    frame: Option<u64>,
    mut metrics: Option<&mut ControlMetrics>,
) -> Stop {
    // Whether a frame was presented since `frame`, when stopping at one.
    let presented = |machine: &Machine<Cpu>| {
        frame.is_some_and(|serial| machine.ext.get::<SurfaceStore>().stats.presentations != serial)
    };
    loop {
        // Before draining host work, so a wake that comes during the
        // slice interrupts the next one.
        wake.take_interrupt();
        let now = Instant::now();
        if now >= until || presented(machine) {
            return Stop::Paused;
        }
        if machine
            .ext
            .get::<Shared>()
            .driver
            .borrow()
            .server
            .kernel_ready()
        {
            let _ = machine.visit_context(None, |env| adv_nt::server::run(env));
        }
        if let Err(error) = deliver_signals(machine) {
            return Stop::Failed(error);
        }
        if let Err(error) = adv_drv::codec::pump(machine) {
            return Stop::Failed(error);
        }
        let step = Instant::now();
        let result = machine.run_slice(Duration::from_millis(10));
        if let Some(metrics) = metrics.as_deref_mut() {
            metrics.run_time += step.elapsed();
        }
        let result = match result {
            SliceResult::Yielded => {
                if presented(machine) {
                    return Stop::Paused;
                }
                if let Err(error) = serve(machine) {
                    return Stop::Failed(error);
                }
                continue;
            }
            SliceResult::Complete(result) => result,
        };
        let deadline = match result {
            RunResult::HostRequest => continue,
            RunResult::Exited(code) => return Stop::Exited(code),
            RunResult::Failed(error) => return Stop::Failed(error.message),
            RunResult::Idle { next_deadline } => {
                if presented(machine) {
                    return Stop::Paused;
                }
                next_deadline
            }
        };
        match serve(machine) {
            Ok(progress) if progress || any_ready(machine) => continue,
            Ok(_) => {}
            Err(error) => return Stop::Failed(error),
        }
        // A call of the last slice can have suspended or ended a thread.
        match deliver_signals(machine) {
            Ok(changed) if changed || any_ready(machine) => continue,
            Ok(_) => {}
            Err(error) => return Stop::Failed(error),
        }
        let deadline = with_notices(machine, deadline);
        if presented(machine) {
            return Stop::Paused;
        }
        let mut wait = until.saturating_duration_since(now);
        if let Some(deadline) = deadline {
            let us = deadline.saturating_sub(machine.sys.clock.now_us());
            wait = wait.min(Duration::from_micros(us));
        }
        if let Some(deadline) = machine.ext.get::<Shared>().driver.borrow().deadline {
            wait = wait.min(deadline.saturating_duration_since(Instant::now()));
        }
        let started = Instant::now();
        let signaled = match wake.wait(Some(wait)) {
            Ok(signaled) => signaled,
            Err(error) => return Stop::Failed(error.to_string()),
        };
        let waited = started.elapsed();
        machine.sys.host_idle(waited, !signaled);
        if let Some(metrics) = metrics.as_deref_mut() {
            metrics.idle_waits += 1;
            metrics.wait_time += waited;
        }
        let _ = machine.visit_context(None, |env| adv_nt::server::run(env));
    }
}

/// Delivers the server's thread signals and wakes to a machine that runs
/// without its family. True when a thread changed.
fn deliver_signals(machine: &mut Machine<Cpu>) -> Result<bool, String> {
    let shared = machine.ext.get::<Shared>().clone();
    let pid = shared.id.get();
    let own: Vec<_> = {
        let signals = &mut shared.driver.borrow_mut().signals;
        signals.extract_if(.., |signal| signal.0 == pid).collect()
    };
    let signaled = !own.is_empty();
    for (_, tid, sig) in own {
        process::signals::deliver(machine, tid, sig)?;
    }
    Ok(process::signals::wake(machine)? || signaled)
}

/// When DirectSound next has position notifications to deliver.
struct SoundDeadline(Option<u64>);
struct VideoDeadline(Option<u64>);

/// The earlier of a guest deadline and the next notification.
fn with_notices(machine: &Machine<Cpu>, deadline: Option<u64>) -> Option<u64> {
    with_notices_ext(&machine.ext, deadline)
}

fn with_notices_ext(ext: &adv_machine::Ext, deadline: Option<u64>) -> Option<u64> {
    let notices = ext.try_get::<SoundDeadline>().and_then(|d| d.0);
    let video = ext.try_get::<VideoDeadline>().and_then(|d| d.0);
    let deadline = match (deadline, video) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    match (deadline, notices) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Pump non-audio host work (media + GPU queues) for a pure 64-bit process.
fn serve_non_audio64(
    vm: &mut adv_machine::amd64::Vm64,
    host: &mut Host64,
    context: u32,
) -> Result<bool, String> {
    let media = adv_drv::media::pump(&mut host.ext, |event| host.services.set_event(event));
    #[cfg(feature = "gpu")]
    {
        let modern = adv_dx::d3d11::pump64(vm, &mut host.services, &mut host.ext, context)?;
        let d3d9 = adv_dx::d3d9::pump64(vm, &mut host.services, &mut host.ext, context)?;
        Ok(d3d9 || modern || media)
    }
    #[cfg(not(feature = "gpu"))]
    {
        let _ = (vm, context);
        Ok(media)
    }
}

/// Pump audio devices (DSound, MIDI, XAudio2) for a pure 64-bit process.
/// Returns true if any audio notification signaled an event or waitable object.
fn serve_audio64(
    vm: &mut adv_machine::amd64::Vm64,
    host: &mut Host64,
    context: u32,
    now: u64,
) -> Result<bool, String> {
    let before = (
        host.services.poll_generation(),
        host.services.released_waits(),
        adv_nt::ntsync::changes(),
    );
    host.ext.get::<adv_device::AudioControl>().sync_clock(now);
    let dsound = adv_dx::dsound::pump64(vm, &mut host.services, &mut host.ext, context)?;
    let midi = adv_drv::audio::midi::native_pump_services(&host.services, &mut host.ext)?;
    let xaudio = adv_dx::xaudio2::pump64(&mut host.services, &mut host.ext)?;
    let notices = dsound.into_iter().chain(midi).chain(xaudio).min();
    if let Some(deadline) = host.ext.try_get_mut::<SoundDeadline>() {
        deadline.0 = notices;
    } else {
        host.ext.insert(SoundDeadline(notices));
    }
    let after = (
        host.services.poll_generation(),
        host.services.released_waits(),
        adv_nt::ntsync::changes(),
    );
    Ok(after != before)
}

/// Take finished host work; true when it made progress, such as a
/// completed readback or media event, that a waiting guest may observe, or
/// released a guest's wait, as an audio callback or notification does.
fn serve(machine: &mut Machine<Cpu>) -> Result<bool, String> {
    let released = machine.sys.released_waits();
    super::video::pump_reads(machine);
    let now = machine.sys.clock.now_us();
    machine
        .ext
        .get::<adv_device::AudioControl>()
        .sync_clock(now);
    let notices = adv_dx::dsound::pump(machine)?;
    let winmm = super::winmm::pump(machine)?;
    let xaudio = adv_dx::xaudio2::pump(machine)?;
    let dmsynth = adv_dx::dmsynth::pump(machine)?;
    let notices = notices
        .into_iter()
        .chain(winmm)
        .chain(xaudio)
        .chain(dmsynth)
        .min();
    if let Some(deadline) = machine.ext.try_get_mut::<SoundDeadline>() {
        deadline.0 = notices;
    } else {
        machine.ext.insert(SoundDeadline(notices));
    }
    let video = adv_dx::dshow::pump_video(machine)?;
    if let Some(deadline) = machine.ext.try_get_mut::<VideoDeadline>() {
        deadline.0 = video;
    } else {
        machine.ext.insert(VideoDeadline(video));
    }
    let media = adv_drv::media::pump(&mut machine.ext, |event| machine.sys.set_event(event));
    let woke = machine.sys.released_waits() != released;
    #[cfg(feature = "gpu")]
    {
        let modern = adv_dx::d3d11::pump(machine)?;
        adv_dx::d3d9::pump(machine).map(|gpu| gpu || modern || media || woke)
    }
    #[cfg(not(feature = "gpu"))]
    Ok(media || woke)
}

fn any_ready(machine: &Machine<Cpu>) -> bool {
    machine.sys.any_ready()
}

fn set_records(machine: &mut Machine<Cpu>, enabled: bool) {
    if !enabled {
        if super::text_records::lines_only(&machine.ext) {
            machine.before_run = None;
            if let Some(provider) = machine.ext.try_get_mut::<probes::Provider>() {
                *provider = Default::default();
            }
        }
        probes::set(machine, Vec::new());
    }
    super::text_records::set(&mut machine.sys, &mut machine.ext, enabled);
    if !enabled {
        machine
            .ext
            .get_mut::<super::fonts::Fonts>()
            .recorded
            .clear();
    }
}

impl Session {
    /// Select the shell's codec mode in `prepare`, before images are mapped.
    pub fn install_codec_kernels(machine: &mut Machine<Cpu>, mode: adv_drv::codec::Mode) {
        adv_drv::codec::install(&mut machine.ext, mode);
    }

    /// Configure the native graphics front before guest code runs.
    #[cfg(feature = "gpu")]
    pub fn configure_graphics(machine: &mut Machine<Cpu>, sm3: bool, cache: Option<PathBuf>) {
        adv_dx::d3d9::set_shader_caps(
            &mut machine.ext,
            adv_dx::d3d9::ShaderCaps {
                sm3,
                ..Default::default()
            },
        );
        adv_dx::d3d9::set_shader_cache(&mut machine.ext, cache);
    }

    /// Start `config.exe` on real time; `prepare` sets up the machine before
    /// the process starts, after the graphics fronts are installed.
    pub fn start(
        config: &Config<'_>,
        wake: WakeEvent,
        prepare: impl FnOnce(&mut Machine<Cpu>) -> Result<(), String>,
    ) -> Result<Session, String> {
        Self::start_with_options(config, wake, &SessionOptions::default(), prepare)
    }

    /// Apply host settings before Wine initializes its devices and file namespace.
    pub fn start_with_options(
        config: &Config<'_>,
        wake: WakeEvent,
        options: &SessionOptions,
        prepare: impl FnOnce(&mut Machine<Cpu>) -> Result<(), String>,
    ) -> Result<Session, String> {
        Host::default().start(config, wake, options, prepare)
    }

    fn start_on(
        host: &mut Host,
        config: &Config<'_>,
        wake: WakeEvent,
        options: &SessionOptions,
        prepare: impl FnOnce(&mut Machine<Cpu>) -> Result<(), String>,
    ) -> Result<Session, String> {
        host.check(config)?;
        adv_device::midi::set_bank(options.sound_bank.clone());
        let exe = config
            .exe
            .map(std::path::absolute)
            .transpose()
            .map_err(|e| e.to_string())?;
        let config = Config {
            exe: exe.as_deref(),
            ..*config
        };
        let module = |name: &str| {
            let path = config.dist.join(MODULES).join(name);
            std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))
        };
        let (ntdll, apisets) = (module("ntdll.dll")?, module("apisetschema.dll")?);
        let (prefix, drive, lock) = host.prefix(&config)?;
        let prepared = files::prepare(&config, options, &prefix)?;
        let process_config = Config {
            fonts: "",
            ..config
        };

        let mut clock = adv_machine::Clock::real();
        clock.wall_offset_us = i64::from(options.profile.date_offset_days) * 86_400_000_000;
        let shared = host.connect(&config, &mut clock, &wake, prepared.mounts.clone(), lock)?;
        let lease = host::Lease(shared.clone());
        let socket = shared
            .driver
            .borrow()
            .server
            .socket_dir()
            .ok_or("the server has no socket")?;

        let audio = adv_device::AudioControl::new(true);
        host.boot(
            &config,
            &prefix,
            &drive,
            &socket,
            &mut clock,
            &wake,
            &shared,
            &prepared.mounts,
            (&ntdll, &apisets),
            &audio,
        )?;

        let mut fonts = host.fonts.prepare(&config, &prefix, &drive, options)?;
        let config = process_config;
        let (connection, registered) =
            Connection::connect(&socket, &mut shared.clone(), Time::now(&mut clock))
                .map_err(|e| e.to_string())?;
        let mut machine = new_machine(&config, &drive, clock, &wake, &audio, registered.pid)?;
        machine.ext.insert(prepared.mounts);
        let stub_gaps = Rc::new(RefCell::new(adv_nt::exception::StubGaps::default()));
        machine.ext.insert(stub_gaps.clone());
        let wine_logs = Rc::new(RefCell::new(adv_nt::unix::WineLogCounts::default()));
        machine.ext.insert(wine_logs.clone());
        let links = Rc::new(RefCell::new(adv_nt::unix::Links::default()));
        machine.ext.insert(links.clone());
        let wide_child = wide::Refused::default();
        machine.ext.insert(wide_child.clone());
        let milestones = std::sync::Arc::new(adv_device::Milestones::default());
        audio.set_milestones(milestones.clone());
        machine.ext.insert(milestones.clone());
        machine.ext.get_mut::<SurfaceStore>().milestones = Some(milestones.clone());
        prepare(&mut machine)?;
        machine.sys.paces_frames = prepared
            .host_image
            .as_deref()
            .is_some_and(super::musica::runs);
        let hotpatch = hotpatch::load(&prefix, prepared.host_image.as_deref());
        machine.ext.insert(hotpatch.clone());
        // A program's output replaces the game's; its input reads what it is
        // given, or nothing.
        let output = options.program.as_ref().and_then(|program| program.output);
        let input = options.program.as_ref().and_then(|program| program.input);
        let nothing = output
            .filter(|_| input.is_none())
            .map(|_| std::fs::File::open("/dev/null"))
            .transpose()
            .map_err(|e| format!("/dev/null: {e}"))?;
        let startup = Startup {
            image: &prepared.image,
            command_line: &prepared.command_line,
            directory: &prepared.start,
            environment: ENVIRONMENT,
            locale: config.locale,
            profile: &options.profile,
            debug: config.debug,
            stdin: input.or(nothing.as_ref().map(std::os::fd::AsRawFd::as_raw_fd)),
            stdout: output.or(config.stdout),
            stderr: output,
            graphics_driver: super::GRAPHICS_DRIVER,
            fonts: config.fonts,
        };
        adv_drv::codec::vorbisfile::prepare(
            &mut machine.ext,
            &prefix.join("dosdevices"),
            startup.image,
            false,
        );
        let started = process::start_connected(
            &mut machine,
            &ntdll,
            &apisets,
            &startup,
            &prefix,
            Box::new(shared.clone()),
            (connection, registered),
        )
        .map_err(|e| e.to_string())?;
        let mut system = locale::SystemState::new(config.locale, &options.profile);
        let configured = fonts
            .install(&mut machine)
            .and_then(|_| fonts.apply(&mut machine))
            .and_then(|_| system.apply(&mut machine))
            .and_then(|_| system.apply_process(&mut machine, startup.image))
            .and_then(|_| super::xaudio2::activate(&mut machine, started.main));
        if let Err(error) = configured {
            let _ = system.restore(&shared, &mut machine.sys.clock);
            fonts.restore(&mut machine)?;
            return Err(error);
        }
        adv_nt::identity::note_ntdll(&mut machine, &config.dist.join(NTDLL), &ntdll);
        shared.id.set(started.thread.unix_pid);
        machine
            .ext
            .insert(if dist_arch(config.dist) == PrefixArch::Win64 {
                process::Children::unified()
            } else {
                process::Children::default()
            });
        machine.ext.insert(shared.clone());
        // Attach the write journal AFTER startup, font setup and COM activation
        // so Hitode's own prefix preparations never enter the session log (WINE-SES-16).
        let (write_journal, save_context) = if config.exe.is_some() && !prepared.script {
            let journal: adv_nt::journal::SharedJournal = Rc::default();
            machine.ext.insert(journal.clone());
            let mut context = saves::SaveTrackingContext::new(
                prepared.game_dir,
                drive.clone(),
                options.install_dir.clone(),
                prepared.replaced_files,
            );
            context.arch = prefix_arch(config.prefix)?;
            (Some(journal), Some(context))
        } else {
            (None, None)
        };
        Ok(Session {
            mixed: None,
            main_process: machine.sys.pid,
            machine,
            failed_process: None,
            processes_spawned: 1,
            stub_gaps,
            wine_logs,
            links,
            wide_child,
            wide_child_at: None,
            write_journal,
            save_context,
            last_snapshot_revision: Cell::new(0),
            milestones,
            _lease: lease,
            wake,
            audio,
            metrics: ControlMetrics::default(),
            fonts,
            system,
            foreground: Foreground {
                presenter: shared.id.get(),
                dialog: None,
            },
            schedule_cursor: shared.id.get(),
            next_process: None,
            delivered: 0,
            retired_debug: [0; 8],
            retired_boundaries: Default::default(),
            retired_fonts: Default::default(),
            shared,
            finished: None,
            idle: BTreeMap::new(),
            standing: Standing::default(),
            settings: Settings {
                time_skip: None,
                held_input: None,
                exe: prepared.host_image,
                dist: config.dist.to_owned(),
                prefix: prefix.clone(),
                drive: drive.clone(),
                locale: config.locale,
                profile: options.profile.clone(),
                fonts: config.fonts.to_owned(),
                debug: config.debug.to_owned(),
                width: config.width,
                height: config.height,
                jit: config.jit,
                ntdll,
                apisets,
                hotpatch,
            },
        })
    }

    /// Run the family on its single execution owner.
    pub fn run(&mut self, until: Instant) -> Stop {
        self.run_family(until, false)
    }
    pub fn run_ui(&mut self, until: Instant) -> Stop {
        self.run_family(until, true)
    }

    /// Stop the host audio callback before suspending the family's clocks and PCM.
    pub fn set_suspended(&mut self, suspended: bool) {
        if let Some(mixed) = &mut self.mixed {
            mixed.suspended(suspended);
        }
        let set = |machine: &mut Machine<Cpu>| {
            if suspended {
                machine.sys.clock.pause();
            } else {
                machine.sys.clock.resume();
            }
        };
        set(&mut self.machine);
        for machine in self.shared.driver.borrow_mut().parked.values_mut() {
            set(machine);
        }
        self.audio.suspend(suspended);
    }

    fn run_family(&mut self, until: Instant, stop_frame: bool) -> Stop {
        if let Some(pid) = self.next_process.take()
            && self.shared.id.get() != pid
            && self.shared.driver.borrow().parked.contains_key(&pid)
            && let Err(error) = self.select(pid)
        {
            return Stop::Failed(error);
        }
        let front = self.foreground.id();
        let mut result = if self.mixed.is_some() {
            self.run_mixed(until, stop_frame)
        } else {
            self.run_family_inner(until, stop_frame)
        };
        // A moved line reader reattaches before the new child can move it
        // again. The child stays pending and starts on the next run.
        let moved = matches!(result, Stop::Paused)
            && self.foreground.id() != front
            && self.has_line_reader();
        if self.mixed.is_none()
            && !moved
            && self
                .machine
                .ext
                .get::<process::Children>()
                .pending
                .iter()
                .any(|child| child.machine != adv_nt::server::MACHINE_I386)
        {
            result = self.run_mixed(until, stop_frame);
        }
        if self.wide_child_at.is_none() && self.wide_child.get() {
            self.wide_child_at = Some(self.presented_frames());
        }
        if matches!(result, Stop::Failed(_)) {
            self.failed_process = Some(
                self.mixed
                    .as_ref()
                    .and_then(Mixed::failed_pid)
                    .unwrap_or(self.machine.sys.pid),
            );
        }
        let current = self.shared.id.get();
        let foreground = self.foreground.id();
        if current != foreground && self.shared.driver.borrow().parked.contains_key(&foreground) {
            self.next_process = Some(current);
            if let Err(error) = self.select(foreground) {
                return Stop::Failed(error);
            }
        }
        result
    }

    fn run_family_inner(&mut self, until: Instant, stop_frame: bool) -> Stop {
        if let Some(code) = self.finished {
            return Stop::Exited(code);
        }
        let frame = self.presented_frames();
        let foreground = self.foreground.id();
        let mut check_children = true;
        let mut check_delivery = true;
        loop {
            // A new delivery after clearing the interrupt either shows up
            // here or interrupts the machine or the retained wait below.
            self.wake.take_interrupt();
            if self.wake.frontend_pending() || Instant::now() >= until {
                return Stop::Paused;
            }
            // A frame pause can leave a child request pending across a process switch.
            if std::mem::take(&mut check_children)
                && let Err(error) = self.spawn_children()
            {
                return Stop::Failed(error);
            }
            if !self
                .machine
                .ext
                .get::<process::Children>()
                .pending
                .is_empty()
            {
                return Stop::Paused;
            }
            // Kernel readiness wakes the session even while guest threads stay
            // ready; step the server now so ready descriptors are neither
            // delayed nor left undrained across slices (SRV-EVENT-2).
            if self.shared.driver.borrow().server.kernel_ready() {
                let _ = self
                    .machine
                    .visit_context(None, |env| adv_nt::server::run(env));
                check_delivery = true;
            }
            if std::mem::replace(&mut check_delivery, true)
                && let Err(error) = self.deliver()
            {
                return Stop::Failed(error);
            }
            let before = self.presented_frames();
            // Images mapped in the last slice take their text probes now.
            probes::refresh(&mut self.machine);
            if let Err(error) = adv_drv::codec::pump(&mut self.machine) {
                return Stop::Failed(error);
            }
            let started = Instant::now();
            let activity = self.machine.sys.clock.activity();
            let result =
                if let Some(code) = self.machine.sys.process_identity.completion.exit_code() {
                    SliceResult::Complete(RunResult::Exited(code))
                } else {
                    self.machine.run_slice(Duration::from_millis(10))
                };
            self.metrics.run_time += started.elapsed();
            // Finished host work can wake a waiting guest; it must run now,
            // not after the next unrelated wake or deadline. A context that is
            // merely ready, such as a proven-idle poll, does not count.
            let served = match serve(&mut self.machine) {
                Ok(served) => served,
                Err(error) => return Stop::Failed(error),
            };
            let id = self.shared.id.get();
            self.schedule_cursor = id;
            if !self.shared.driver.borrow().parked.is_empty() {
                let presented = self.presented_frames() != before
                    && adv_drv::user::input::presented_window(&self.machine.ext).is_some();
                let dialog = project::has_activatable_dialog(&self.machine.ext);
                if let Err(error) =
                    self.set_foreground(self.foreground.after_slice(id, presented, dialog))
                {
                    return Stop::Failed(error);
                }
            }
            match result {
                SliceResult::Complete(RunResult::Exited(code)) => {
                    self.machine.ext.get::<process::Children>().exited();
                    // A process that crashed for its hot-patch slack hands
                    // the session to its copy (WINE-SRC-6).
                    let respawned = adv_nt::hotpatch::respawned(&self.machine.ext);
                    if respawned
                        && let Some(exe) = &self.settings.exe
                        && let Err(error) =
                            hotpatch::save(&self.settings.prefix, exe, &self.settings.hotpatch)
                    {
                        log::warn!("hot-patch slack: {error}");
                    }
                    self.audio.remove_owner(self.machine.sys.pid);
                    let shown =
                        self.foreground.id() == id && project::view(&self.machine.ext).top != 0;
                    let visible = self
                        .shared
                        .driver
                        .borrow()
                        .parked
                        .values()
                        .any(|m| project::view(&m.ext).windows.iter().any(|w| w.visible));
                    if shown && !visible && !respawned {
                        for machine in self.shared.driver.borrow().parked.values() {
                            let counts = debug::counters(machine);
                            for (total, count) in self.retired_debug.iter_mut().zip(counts) {
                                *total += count;
                            }
                            self.retired_boundaries
                                .merge(&adv_nt::counters::Boundaries::of(&machine.ext));
                            debug::merge_api_diagnostics(machine, &mut self.stub_gaps.borrow_mut());
                            debug::merge_unresolved_fonts(machine, &mut self.retired_fonts);
                        }
                        self.shared.driver.borrow_mut().parked.clear();
                        self.finished = Some(code);
                        project::stopped(&mut self.machine.ext);
                        return Stop::Exited(code);
                    }
                    let next = self.shared.driver.borrow().parked.keys().next().copied();
                    if let Some(next) = next {
                        if let Err(error) = self.select(next) {
                            return Stop::Failed(error);
                        }
                        if let Err(error) =
                            self.set_foreground(self.foreground.after_exit(id, next))
                        {
                            return Stop::Failed(error);
                        }
                        let retired = self.shared.driver.borrow_mut().parked.remove(&id).unwrap();
                        for (total, count) in
                            self.retired_debug.iter_mut().zip(debug::counters(&retired))
                        {
                            *total += count;
                        }
                        self.retired_boundaries
                            .merge(&adv_nt::counters::Boundaries::of(&retired.ext));
                        debug::merge_api_diagnostics(&retired, &mut self.stub_gaps.borrow_mut());
                        debug::merge_unresolved_fonts(&retired, &mut self.retired_fonts);
                        drop(retired);
                        self.idle.remove(&id);
                        // Closing the exited process's channels signals waiters in the server.
                        let _ = self
                            .machine
                            .visit_context(None, |env| adv_nt::server::run(env));
                        if self
                            .machine
                            .visit_context(None, |env| adv_nt::server::deliver(env))
                            .unwrap_or(false)
                        {
                            self.idle.remove(&next);
                        }
                        check_children = true;
                    } else {
                        self.finished = Some(code);
                        project::stopped(&mut self.machine.ext);
                        return Stop::Exited(code);
                    }
                }
                SliceResult::Complete(RunResult::Failed(error)) => {
                    return Stop::Failed(error.message);
                }
                SliceResult::Complete(RunResult::Idle { .. }) if served => {
                    self.idle.remove(&id);
                }
                SliceResult::Complete(RunResult::Idle { next_deadline }) => {
                    let deadline = with_notices(&self.machine, next_deadline);
                    self.idle.insert(id, deadline);
                }
                _ => {
                    self.idle.remove(&id);
                }
            }
            if self.shared.id.get() == id {
                let worked = self.machine.sys.clock.activity() != activity;
                self.standing.after_slice(&mut self.idle, id, worked);
            }
            // Let the live reader reattach before another process can take
            // the foreground again in this run.
            if self.foreground.id() != foreground && self.has_line_reader() {
                return Stop::Paused;
            }
            if matches!(result, SliceResult::Complete(RunResult::HostRequest))
                && self
                    .machine
                    .ext
                    .try_get::<probes::Provider>()
                    .is_some_and(|provider| provider.ready)
            {
                return Stop::Paused;
            }
            if stop_frame && self.presented_frames() != frame {
                return Stop::Paused;
            }
            // Process creation returns the execution lease to start its child.
            if (std::mem::take(&mut check_children)
                || matches!(result, SliceResult::Complete(RunResult::HostRequest)))
                && let Err(error) = self.spawn_children()
            {
                return Stop::Failed(error);
            }
            if !self
                .machine
                .ext
                .get::<process::Children>()
                .pending
                .is_empty()
            {
                return Stop::Paused;
            }
            // Server pipes wake waiting clients; parked clients do no guest work.
            let ids: Vec<_> = {
                let driver = self.shared.driver.borrow();
                if driver.parked.is_empty() {
                    Vec::new()
                } else {
                    driver.parked.keys().copied().collect()
                }
            };
            for pid in &ids {
                let mut machine = self.shared.driver.borrow_mut().parked.remove(pid).unwrap();
                if machine
                    .visit_context(None, |env| adv_nt::server::deliver(env))
                    .unwrap_or(false)
                {
                    self.idle.remove(pid);
                }
                self.shared.driver.borrow_mut().parked.insert(*pid, machine);
            }
            let now = self.machine.sys.clock.now_us();
            let ready = next_ready_pid(&ids, self.schedule_cursor, &self.idle, now);
            if let Some(pid) = ready {
                if let Err(error) = self.select(pid) {
                    return Stop::Failed(error);
                }
                check_children = true;
                continue;
            }
            if !self.idle.contains_key(&self.shared.id.get()) {
                continue;
            }
            // Let server timers fire even when every client is waiting.
            let idle_count = self.idle.len();
            loop {
                let now = self.machine.sys.clock.now_us();
                let guest_deadline = self.idle.values().flatten().copied().min();
                if guest_deadline.is_some_and(|deadline| deadline <= now) {
                    break;
                }
                if self.wake.frontend_pending() || Instant::now() >= until {
                    self.idle.clear();
                    return Stop::Paused;
                }
                let server_deadline = self
                    .shared
                    .driver
                    .borrow()
                    .guest_deadline
                    .map(|ticks| self.machine.sys.timer_tick(ticks.div_ceil(10)));
                let host_wait = until.saturating_duration_since(Instant::now());
                let guest_wait = guest_deadline
                    .map(|deadline| Duration::from_micros(deadline.saturating_sub(now)));
                let server_wait = server_deadline
                    .map(|deadline| Duration::from_micros(deadline.saturating_sub(now)));
                let wait = [Some(host_wait), guest_wait, server_wait]
                    .into_iter()
                    .flatten()
                    .min()
                    .unwrap();
                let server_only = !self.machine.sys.clock.is_virtual()
                    && server_wait
                        .is_some_and(|sw| sw < host_wait && guest_wait.is_none_or(|gw| sw < gw));
                self.machine
                    .sys
                    .clock
                    .begin_wait(Some(now + wait.as_micros() as u64));
                let started = Instant::now();
                let signaled = match self.wake.wait(Some(wait)) {
                    Ok(signaled) => signaled,
                    Err(error) => return Stop::Failed(error.to_string()),
                };
                let waited = started.elapsed();
                self.machine.sys.schedule_trace.event(
                    "host_wait",
                    0,
                    wait.as_nanos() as u64,
                    waited.as_nanos() as u64,
                    u64::from(signaled),
                );
                self.metrics.idle_waits += 1;
                self.metrics.wait_time += waited;
                let sys = &mut self.machine.sys;
                sys.host_idle(waited, !signaled);
                if sys.stats.wait_diagnostics.is_some() {
                    let ready = sys.any_ready();
                    if let Some(diagnostics) = &mut sys.stats.wait_diagnostics {
                        diagnostics.host_wait(Some(wait), waited, !signaled, ready);
                    }
                }
                if let Some(budget) = &mut sys.stats.frame_budget {
                    budget.wait(Some(wait), waited, !signaled);
                }
                let active_delivered = self
                    .machine
                    .visit_context(None, |env| adv_nt::server::run(env))
                    .unwrap_or(false);
                // Only the execution owner steps the server. A settled delivery
                // pass can carry through to the next slice.
                check_delivery = match self.deliver() {
                    Ok(check) => check,
                    Err(error) => return Stop::Failed(error),
                };
                let mut parked_delivered = false;
                for pid in &ids {
                    let mut machine = self.shared.driver.borrow_mut().parked.remove(pid).unwrap();
                    if machine
                        .visit_context(None, |env| adv_nt::server::deliver(env))
                        .unwrap_or(false)
                    {
                        self.idle.remove(pid);
                        parked_delivered = true;
                    }
                    self.shared.driver.borrow_mut().parked.insert(*pid, machine);
                }
                // A server housekeeping timer (such as the 16 ms shared-clock
                // refresh) must not cut a guest's idle wait short when it
                // delivered no wake-up.
                let next_server_due =
                    self.shared
                        .driver
                        .borrow()
                        .guest_deadline
                        .is_some_and(|ticks| {
                            self.machine.sys.timer_tick(ticks.div_ceil(10))
                                <= self.machine.sys.clock.now_us()
                        });
                if !server_only
                    || signaled
                    || active_delivered
                    || parked_delivered
                    || self.idle.len() < idle_count
                    || next_server_due
                {
                    break;
                }
            }
            self.idle.clear();
        }
    }

    /// Deliver this server generation. True keeps the next delivery check.
    fn deliver(&mut self) -> Result<bool, String> {
        let signals = {
            let mut driver = self.shared.driver.borrow_mut();
            if driver.generation == self.delivered {
                return Ok(false);
            }
            self.delivered = driver.generation;
            std::mem::take(&mut driver.signals)
        };
        for (pid, tid, sig) in signals {
            if pid == self.shared.id.get() {
                process::signals::deliver(&mut self.machine, tid, sig)?;
                self.idle.remove(&pid);
            } else {
                let target = self.shared.driver.borrow_mut().parked.remove(&pid);
                if let Some(mut machine) = target {
                    process::signals::deliver(&mut machine, tid, sig)?;
                    self.shared.driver.borrow_mut().parked.insert(pid, machine);
                    self.idle.remove(&pid);
                }
            }
        }
        if process::signals::wake(&mut self.machine)? {
            self.idle.remove(&self.shared.id.get());
        }
        let ids = {
            let driver = self.shared.driver.borrow();
            if driver.parked.is_empty() {
                return Ok(driver.generation != self.delivered);
            }
            driver.parked.keys().copied().collect::<Vec<_>>()
        };
        for pid in ids {
            let mut machine = self.shared.driver.borrow_mut().parked.remove(&pid).unwrap();
            if process::signals::wake(&mut machine)? {
                self.idle.remove(&pid);
            }
            self.shared.driver.borrow_mut().parked.insert(pid, machine);
        }
        Ok(true)
    }

    // The old process may still own the current slice while the reader has
    // already moved to the parked foreground process.
    fn has_line_reader(&self) -> bool {
        super::text_records::lines_only(&self.machine.ext)
            || self
                .shared
                .driver
                .borrow()
                .parked
                .values()
                .any(|m| super::text_records::lines_only(&m.ext))
    }

    fn set_foreground(&mut self, next: Foreground) -> Result<(), String> {
        let id = next.id();
        if self.foreground.id() == id {
            self.foreground = next;
            return Ok(());
        }
        let current = self.shared.id.get();
        self.select(self.foreground.id())?;
        let mut target = self
            .shared
            .driver
            .borrow_mut()
            .parked
            .remove(&id)
            .ok_or("foreground process disappeared")?;
        let memory = crate::graphics::guest_memory(&mut self.machine.cpu);
        self.machine
            .ext
            .get_mut::<SurfaceStore>()
            .transfer_frame_mailbox_to(target.ext.get_mut::<SurfaceStore>(), &memory)?;
        // Only the foreground process owns the live reader. Addresses and
        // font identifiers belong to its address space.
        if super::text_records::lines_only(&self.machine.ext) {
            self.set_text_records(false);
            super::text_records::start_lines(&mut target.ext);
        }
        self.shared.driver.borrow_mut().parked.insert(id, target);
        self.foreground = next;
        self.select(current)
    }

    fn select(&mut self, id: i32) -> Result<(), String> {
        // A closing dialog gives up the foreground in its own execution slice.
        if id == self.shared.id.get() {
            return Ok(());
        }
        let mut next = self
            .shared
            .driver
            .borrow_mut()
            .parked
            .remove(&id)
            .ok_or("unknown process")?;
        next.sys.clock = self.machine.sys.clock.clone();
        std::mem::swap(&mut self.machine, &mut next);
        self.shared
            .driver
            .borrow_mut()
            .parked
            .insert(self.shared.id.get(), next);
        self.shared.id = self.machine.ext.get::<Shared>().id.clone();
        Ok(())
    }

    /// Interpreter fallbacks of AMD64 processes in this family.
    pub fn interpreter_fallbacks(&self) -> u64 {
        self.mixed.as_ref().map_or(0, Mixed::fallbacks)
    }

    pub fn control_metrics(&self) -> &ControlMetrics {
        &self.metrics
    }

    /// Takes the raw write journal and anchor context before session teardown
    /// so `Session::drop`'s font restoration cannot pollute it, and settlement
    /// can run against the flushed server afterwards (WINE-SES-16).
    pub fn take_save_journal(&mut self) -> Option<saves::PendingSaves> {
        let journal = self.write_journal.take()?;
        let context = self.save_context.take()?;
        let taken = std::mem::take(&mut *journal.borrow_mut());
        Some(saves::PendingSaves {
            journal: taken,
            context,
        })
    }

    /// Clones the raw write journal and anchor context in memory without any
    /// filesystem I/O so pause/background checkpoints can settle off the
    /// execution thread.
    pub fn clone_save_journal(&self) -> Option<saves::PendingSaves> {
        clone_journal(
            self.write_journal.as_ref()?,
            self.save_context.as_ref()?,
            &self.last_snapshot_revision,
        )
    }

    /// Produces a non-destructive snapshot of save locations observed so far
    /// while the session is still running.
    pub fn save_snapshot(&self) -> Option<saves::SaveObservation> {
        let pending = self.clone_save_journal()?;
        let observation = pending.settle_offline();
        (!observation.is_empty()).then_some(observation)
    }

    fn text_machine(&self) -> &Machine<Cpu> {
        match self.mixed.as_ref().and_then(Mixed::front) {
            Some(family::Member::I386(machine)) => machine,
            _ => &self.machine,
        }
    }

    fn text_machine_mut(&mut self) -> &mut Machine<Cpu> {
        match self.mixed.as_mut().and_then(Mixed::front_mut) {
            Some(family::Member::I386(machine)) => machine,
            _ => &mut self.machine,
        }
    }

    /// Read the presented process's guest address space.
    pub fn inspect_memory(&self, address: u32, len: u32) -> Result<Vec<u8>, String> {
        let mut bytes = vec![0; len as usize];
        self.text_machine()
            .cpu
            .read(address, &mut bytes)
            .map_err(|error| error.to_string())?;
        Ok(bytes)
    }

    /// Reset the wait and frame statistics supported by this stack.
    pub fn reset_metrics(&mut self) {
        self.metrics = ControlMetrics::default();
        if let Some(diagnostics) = &mut self.machine.sys.stats.wait_diagnostics {
            diagnostics.reset();
        }
        let total = self.machine.sys.stats.total;
        if let Some(budget) = &mut self.machine.sys.stats.frame_budget {
            use crate::Engine;
            budget.reset(total, self.machine.cpu.frame_counters());
        }
    }

    /// The first module in the program's static import closure that neither
    /// its directory nor system32 holds: why its process would end with
    /// `STATUS_DLL_NOT_FOUND`.
    pub fn missing_import(&self) -> Option<String> {
        missing_import(
            self.settings.exe.as_deref()?,
            &adv_unix::builtin::system_directory(&self.settings.drive),
        )
    }

    /// Whether the session failed because a `.NET` / CLR program required
    /// Wine Mono, which Hitode does not bundle.
    pub fn missing_dotnet_runtime(&self, exit_code: Option<u32>) -> bool {
        if has_missing_dotnet_log(&self.wine_logs.borrow()) {
            return true;
        }
        exit_code == Some(u32::MAX)
            && !self
                .machine
                .ext
                .get::<adv_nt::file::volume::Mounts>()
                .mono_runtime()
                .is_some_and(|root| root.join("bin/libmono-2.0-x86.dll").is_file())
            && self
                .settings
                .exe
                .as_deref()
                .is_some_and(imports_dotnet_entry)
    }

    /// The frames presented since a program of this session tried to start a
    /// 64-bit one, which its Win32 prefix cannot run (PROC-CREATE-6); None when
    /// none did.
    pub fn frames_since_refused_child(&self) -> Option<u64> {
        self.wide_child_at
            .map(|at| self.presented_frames().saturating_sub(at))
    }

    /// Web and mail addresses the guest asked to open since the last call.
    pub fn take_links(&mut self) -> Vec<String> {
        std::mem::take(&mut self.links.borrow_mut().0)
    }

    /// Starts or stops keeping text records (WINE-UNIX-8). Stopping discards
    /// the records not yet taken and removes the text probes.
    pub fn set_text_records(&mut self, enabled: bool) {
        set_records(self.text_machine_mut(), enabled);
    }

    /// The characters glyph index `glyph` stands for in a text record's
    /// font, from the font's cmap; empty for an unknown font or glyph.
    pub fn glyph_characters(&mut self, font: u32, glyph: u32) -> Vec<u32> {
        super::fonts::glyph_characters(&mut self.text_machine_mut().ext, font, glyph)
    }

    /// Installs `probes` in place of the text probes (EXEC-PROBE-1), each
    /// in the mapped image its file name names. Their hits join the text
    /// records, which must be on. When the mapped images change, they are
    /// bound again before the next slice runs.
    pub fn set_text_probes(&mut self, probes: Vec<TextProbe>) -> Vec<adv_machine::probes::Binding> {
        probes::set(self.text_machine_mut(), probes)
    }

    /// Text records kept since the last call; empty while records are off.
    pub fn take_text_records(&mut self) -> super::text_records::TextBatch {
        super::text_records::take(&mut self.text_machine_mut().ext)
    }

    /// The window surfaces text records can land in, by their pixels' address.
    pub fn window_planes(&self) -> Vec<WindowPlane> {
        self.with_ext(adv_drv::user::window_planes)
    }

    /// Frames presented so far.
    pub fn presented_frames(&self) -> u64 {
        self.with_ext(|ext| ext.get::<SurfaceStore>().stats.presentations)
    }

    pub fn audio_stream(&self) -> adv_device::AudioStream {
        self.audio.stream()
    }

    /// The latest frame [`Session::capture`] took.
    pub fn frame(&self) -> &crate::Snapshot {
        &self.machine.ext.get::<SurfaceStore>().presenter
    }

    /// Take the latest presented frame into [`Session::frame`], reading a
    /// native one back from the GPU.
    pub fn capture(&mut self) -> Result<(), String> {
        if let Some(front) = self.mixed.as_mut().and_then(Mixed::front_mut) {
            let out = &mut self.machine.ext.get_mut::<SurfaceStore>().presenter;
            return front.capture(|frame| {
                out.width = frame.width;
                out.height = frame.height;
                out.frames = frame.frames;
                out.bgra.clone_from(&frame.bgra);
                out.damage.clone_from(&frame.damage);
            });
        }
        capture(&mut self.machine)
    }

    /// Attach the shared GPU to the Direct3D fronts. Call from the
    /// `prepare` of [`Session::start`].
    #[cfg(feature = "gpu")]
    pub fn attach_gpu(
        machine: &mut Machine<Cpu>,
        gpu: adv_device::gpu::Gpu,
        wake: WakeEvent,
    ) -> Result<(), String> {
        machine
            .ext
            .get_mut::<SurfaceStore>()
            .set_deferred_presentation(true)?;
        let modern = gpu.fork_front().map_err(|error| error.to_string())?;
        adv_dx::d3d9::set_gpu(&mut machine.ext, gpu)?;
        let background = machine.cpu.background_sender()?;
        adv_dx::d3d9::set_background(&mut machine.ext, background, wake.clone());
        adv_dx::d3d11::configure_gpu(
            machine,
            modern,
            adv_dx::d3d11::caps::Coverage::production(),
            wake,
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/wine/server_quiet.rs"]
mod server_quiet;

#[cfg(test)]
mod link_tests {
    // spec: WINE-SES-1, WINE-SES-3
    #[test]
    fn qualified_and_bare_template_modules_use_the_recorded_source() {
        use std::fs;
        let root = std::env::temp_dir().join(format!("adv-links-{}", std::process::id()));
        let drive = root.join("drive_c");
        let dist = root.join("dist");
        for directory in [super::MODULES, super::MODULES64] {
            let modules = dist.join(directory);
            fs::create_dir_all(&modules).unwrap();
            for name in ["a.dll", "dxgi.dll", "dxgi_v6.dll"] {
                fs::write(modules.join(name), directory).unwrap();
            }
        }
        let entries = [
            (
                "windows/system32/wbem/a.dll",
                "x86_64-windows/a.dll",
                super::MODULES64,
            ),
            (
                "windows/syswow64/wbem/a.dll",
                "i386-windows/a.dll",
                super::MODULES,
            ),
            ("windows/command/a.dll", "a.dll", super::MODULES),
        ];
        for (path, module, directory) in entries {
            super::link_template(&dist, &drive, &format!("drive_c/{path}\t{module}\n")).unwrap();
            assert_eq!(
                fs::read_link(drive.join(path)).unwrap(),
                dist.join(directory).join("a.dll")
            );
        }
        let bare = "drive_c/windows/system32/wbem/b.dll\ta.dll";
        let native = drive.join("windows/system32/wbem/b.dll");
        let wow = drive.join("windows/syswow64/wbem/b.dll");
        super::link_template(&dist, &drive, bare).unwrap();
        assert_eq!(fs::read_to_string(&native).unwrap(), super::MODULES64);
        assert_eq!(fs::read_to_string(&wow).unwrap(), super::MODULES);
        fs::remove_file(dist.join(super::MODULES64).join("a.dll")).unwrap();
        super::link_template(&dist, &drive, bare).unwrap();
        assert!(!native.is_symlink());
        assert_eq!(fs::read_to_string(&wow).unwrap(), super::MODULES);

        let dxgi = "drive_c/windows/system32/wbem/dxgi.dll\tdxgi.dll\n\
                    drive_c/windows/syswow64/wbem/dxgi.dll\ti386-windows/dxgi.dll\n\
                    drive_c/windows/system32/DxGi.DLL\tx86_64-windows/dxgi_v6.dll\n\
                    drive_c/windows/syswow64/alias.dll\ti386-windows/dxgi.dll";
        let targets = [
            (native.with_file_name("dxgi.dll"), super::MODULES64),
            (wow.with_file_name("dxgi.dll"), super::MODULES),
            (drive.join("windows/system32/DxGi.DLL"), super::MODULES64),
            (drive.join("windows/syswow64/alias.dll"), super::MODULES),
        ];
        for (target, _) in &targets {
            std::os::unix::fs::symlink("stale", target).unwrap();
        }
        super::link_template(&dist, &drive, dxgi).unwrap();
        for (target, directory) in targets {
            if cfg!(feature = "gpu") {
                assert_eq!(fs::read_to_string(target).unwrap(), directory);
            } else {
                assert!(!target.is_symlink());
            }
        }
        for module in [
            "arm/a.dll",
            "i386-windows/../a.dll",
            "x86_64-windows/a/b.dll",
            r"i386-windows/a\b.dll",
            "..",
            "i386-windows/",
        ] {
            assert!(
                super::link_template(&dist, &drive, &format!("drive_c/windows/a.dll\t{module}"),)
                    .unwrap_err()
                    .contains("links.tsv")
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    // spec: WINE-SES-3, WINE-SYS-15
    #[test]
    fn user_temp_survives_partial_templates_and_existing_profiles() {
        let root = std::env::temp_dir().join(format!("adv-user-temp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let drive = root.join("drive_c");
        let profile = drive.join("users/player");
        std::fs::create_dir_all(&profile).unwrap();
        super::ensure_user_temp(&drive).unwrap();
        let temp = profile.join("AppData/Local/Temp");
        std::fs::write(temp.join("kept"), b"saved").unwrap();
        super::ensure_user_temp(&drive).unwrap();
        assert_eq!(std::fs::read(temp.join("kept")).unwrap(), b"saved");
        std::fs::remove_dir_all(&temp).unwrap();
        std::fs::write(&temp, b"occupied").unwrap();
        super::ensure_user_temp(&drive).unwrap();
        assert_eq!(std::fs::read(&temp).unwrap(), b"occupied");
        let outside = root.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::remove_dir_all(&profile).unwrap();
        std::os::unix::fs::symlink(&outside, &profile).unwrap();
        super::ensure_user_temp(&drive).unwrap();
        assert!(!outside.join("AppData").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_dangling_link_is_replaced() {
        let root = std::env::temp_dir().join(format!("adv-dangling-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("source.dll");
        std::fs::write(&source, b"pe").unwrap();
        let target = root.join("target.dll");
        std::os::unix::fs::symlink(root.join("moved/source.dll"), &target).unwrap();
        assert!(!target.exists());
        super::link(&source, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"pe");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_relinked_drive_drops_the_last_listing() {
        use adv_nt::path::{Lookup, lookup};
        let root = std::env::temp_dir().join(format!("adv-relinked-drive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (last, next, devices) = (
            root.join("last"),
            root.join("next"),
            root.join("dosdevices"),
        );
        for dir in [&last, &next, &devices] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(next.join("data1.arc"), b"").unwrap();
        super::link(&last, &devices.join("d:")).unwrap();
        let name = |name: &str| {
            let name = format!(r"\??\D:\{name}"); // privacy: allow authored guest drive path
            name.encode_utf16().collect::<Vec<u16>>()
        };
        // Enough absent names for the last game's root to be listed.
        for index in 0..40 {
            let probe = lookup(&devices, &name(&format!("probe{index}.dat")));
            assert!(matches!(probe, Ok(Lookup::Missing(_))));
        }
        super::link(&next, &devices.join("d:")).unwrap();
        assert!(matches!(
            lookup(&devices, &name("data1.arc")),
            Ok(Lookup::Found(_))
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }

    // spec: WINE-SES-3, WINE-SYS-15
    #[test]
    fn documents_respects_profile_case_and_existing_entries() {
        let root = std::env::temp_dir().join(format!("adv-documents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let drive = root.join("drive_c");
        let profile = drive.join("users/player");
        let docs = profile.join("Documents");
        std::fs::create_dir_all(&profile).unwrap();
        super::ensure_documents(&drive).unwrap();
        std::fs::write(docs.join("kept"), b"saved").unwrap();
        super::ensure_documents(&drive).unwrap();
        assert_eq!(std::fs::read(docs.join("kept")).unwrap(), b"saved");
        std::fs::remove_dir_all(&docs).unwrap();
        std::fs::write(&docs, b"occupied").unwrap();
        super::ensure_documents(&drive).unwrap();
        assert_eq!(std::fs::read(&docs).unwrap(), b"occupied");
        let outside = root.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::remove_dir_all(&profile).unwrap();
        std::os::unix::fs::symlink(&outside, &profile).unwrap();
        super::ensure_documents(&drive).unwrap();
        assert!(!outside.join("Documents").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    // spec: WINE-SES-1, WINE-SES-3, WINE-SYS-15
    #[test]
    fn prefix_serves_dxgi_with_gpu_and_removes_stale_links_without_gpu() {
        let root = std::env::temp_dir().join(format!("adv-prefix-omit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dist = root.join("dist");
        let template = dist.join(super::TEMPLATE);
        let modules = dist.join(super::MODULES);
        let nls = dist.join("share/wine/nls");
        let prefix_dir = root.join("prefix");
        let exe = root.join("game.exe");
        std::fs::create_dir_all(template.join("drive_c/windows")).unwrap();
        std::fs::create_dir_all(&modules).unwrap();
        std::fs::create_dir_all(&nls).unwrap();
        for reg in ["system.reg", "user.reg", "userdef.reg"] {
            std::fs::write(template.join(reg), b"").unwrap();
        }
        std::fs::write(template.join("links.tsv"), b"").unwrap();
        std::fs::write(modules.join("ntdll.dll"), b"").unwrap();
        std::fs::write(modules.join("dxgi.dll"), b"").unwrap();
        std::fs::write(nls.join("sortdefault.nls"), b"").unwrap();
        std::fs::write(&exe, b"").unwrap();

        let config = super::Config {
            dist: &dist,
            prefix: &prefix_dir,
            drive: None,
            locale: 0x409,
            fonts: "",
            exe: Some(&exe),
            width: 640,
            height: 480,
            jit: true,
            debug: "",
            stdout: None,
        };
        let (_, drive, _) = super::prefix(&config, false).unwrap();
        assert!(drive.join("users/Player/AppData/Local/Temp").is_dir());
        assert!(drive.join("users/Player/Documents").is_dir());
        let system32 = drive.join("windows/syswow64");
        assert!(system32.join("ntdll.dll").symlink_metadata().is_ok());
        let dxgi = system32.join("dxgi.dll");
        let check_dxgi = || {
            if cfg!(feature = "gpu") {
                assert_eq!(std::fs::read_link(&dxgi).unwrap(), modules.join("dxgi.dll"));
            } else {
                assert!(dxgi.symlink_metadata().is_err());
            }
        };
        check_dxgi();

        if cfg!(feature = "gpu") {
            std::fs::remove_file(&dxgi).unwrap();
        }
        std::os::unix::fs::symlink(root.join("removed-bundle/dxgi.dll"), &dxgi).unwrap();
        super::prefix(&config, false).unwrap();
        check_dxgi();

        if !cfg!(feature = "gpu") {
            std::fs::write(&dxgi, b"native").unwrap();
            super::prefix(&config, false).unwrap();
            assert_eq!(std::fs::read(&dxgi).unwrap(), b"native");
        }

        std::fs::remove_dir_all(&root).unwrap();
    }

    // spec: WINE-AUD-13
    #[test]
    fn prefix_installs_default_gm_dls_without_replacing_user_file() {
        let root = std::env::temp_dir().join(format!("adv-prefix-gm-dls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let drive = root.join("drive_c");
        super::super::dmsynth::ensure_gm_dls(&drive).unwrap();
        let gm = drive.join("windows/system32/drivers/gm.dls");
        assert_eq!(
            std::fs::read(&gm).unwrap(),
            adv_dx::dmsynth::default_gm_dls()
        );
        std::fs::write(&gm, b"custom-dls").unwrap();
        super::super::dmsynth::ensure_gm_dls(&drive).unwrap();
        assert_eq!(std::fs::read(&gm).unwrap(), b"custom-dls");
        std::fs::remove_dir_all(&root).unwrap();
    }

    // spec: WINE-SES-1, WINE-SES-10
    #[test]
    fn link_modules_and_template_preserve_regular_game_dlls_across_hot_switch() {
        let root =
            std::env::temp_dir().join(format!("adv-preserve-regular-dll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dist_i386 = root.join("dist-i386");
        let dist_unified = root.join("dist-unified");
        let drive = root.join("drive_c");
        let windows = drive.join("windows");
        std::fs::create_dir_all(windows.join("system32")).unwrap();
        std::fs::create_dir_all(windows.join("syswow64")).unwrap();
        std::fs::create_dir_all(windows.join("globalization/sorting")).unwrap();
        std::fs::create_dir_all(drive.join("Program Files/Common")).unwrap();

        for (dist, wide) in [(&dist_i386, false), (&dist_unified, true)] {
            std::fs::create_dir_all(dist.join(super::MODULES)).unwrap();
            std::fs::create_dir_all(dist.join(super::NLS)).unwrap();
            std::fs::write(dist.join(super::MODULES).join("ntdll.dll"), b"wine32-ntdll").unwrap();
            std::fs::write(dist.join(super::MODULES).join("mfc42.dll"), b"wine32-mfc42").unwrap();
            std::fs::write(dist.join(super::MODULES).join("mf.dll"), b"wine32-mf").unwrap();
            std::fs::write(
                dist.join(super::MODULES).join("xaudio2_7.dll"),
                if wide {
                    &b"unified-xa2"[..]
                } else {
                    &b"i386-xa2"[..]
                },
            )
            .unwrap();
            std::fs::write(dist.join(super::NLS).join("l_intl.nls"), b"nls").unwrap();
            if wide {
                std::fs::create_dir_all(dist.join(super::MODULES64)).unwrap();
                std::fs::write(
                    dist.join(super::MODULES64).join("ntdll.dll"),
                    b"wine64-ntdll",
                )
                .unwrap();
                std::fs::write(
                    dist.join(super::MODULES64).join("custom64.dll"),
                    b"wine64-custom",
                )
                .unwrap();
            }
        }

        // Game-installed regular DLLs sharing names with Wine modules and template links.
        let sys32_custom = windows.join("system32/custom64.dll");
        let wow_mfc = windows.join("syswow64/mfc42.dll");
        let wow_xa2 = windows.join("syswow64/xaudio2_7.dll");
        let wow_mf = windows.join("syswow64/mf.dll");
        let mf_orig = windows.join("syswow64/winemf.dll");
        std::fs::write(&wow_mf, b"game-mf").unwrap();
        let tpl_regular = drive.join("Program Files/Common/mfc42.dll");
        std::fs::write(&sys32_custom, b"game-regular-64").unwrap();
        std::fs::write(&wow_mfc, b"game-regular-32").unwrap();
        std::fs::write(&wow_xa2, b"builtin-xaudio2").unwrap();
        std::fs::write(&tpl_regular, b"game-regular-tpl").unwrap();
        // Retained XAudio2 original symlink pointing at old dist.
        let xa2_orig = windows.join("syswow64/hitode_xaudio2_7.dll");
        std::os::unix::fs::symlink(
            dist_i386.join(super::MODULES).join("xaudio2_7.dll"),
            &xa2_orig,
        )
        .unwrap();

        let links_tsv = "drive_c/Program Files/Common/mfc42.dll\ti386-windows/mfc42.dll\n";

        super::link_modules(&dist_i386, &windows).unwrap();
        assert!(!mf_orig.is_symlink());
        assert_eq!(std::fs::read(&wow_mf).unwrap(), b"game-mf");
        let mut builtin = [0; 0x51];
        builtin[0x40..].copy_from_slice(b"Wine builtin DLL\0");
        std::fs::write(&wow_mf, builtin).unwrap();

        // Hot-switch to unified (Win64 + WoW64).
        super::link_modules(&dist_unified, &windows).unwrap();
        super::link_template(&dist_unified, &drive, links_tsv).unwrap();

        // Regular files must remain regular files with untouched contents.
        for (path, expected) in [
            (&sys32_custom, &b"game-regular-64"[..]),
            (&wow_mfc, &b"game-regular-32"[..]),
            (&wow_xa2, &b"builtin-xaudio2"[..]),
            (&wow_mf, &builtin[..]),
            (&tpl_regular, &b"game-regular-tpl"[..]),
        ] {
            assert!(!path.symlink_metadata().unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read(path).unwrap(), expected);
        }
        // Wine-managed symlinks and retained xaudio2 original must update.
        assert_eq!(
            std::fs::read_link(windows.join("system32/ntdll.dll")).unwrap(),
            dist_unified.join(super::MODULES64).join("ntdll.dll")
        );
        assert_eq!(
            std::fs::read_link(windows.join("syswow64/ntdll.dll")).unwrap(),
            dist_unified.join(super::MODULES).join("ntdll.dll")
        );
        assert_eq!(
            std::fs::read_link(&xa2_orig).unwrap(),
            dist_unified.join(super::MODULES).join("xaudio2_7.dll")
        );
        assert_eq!(
            std::fs::read_link(&mf_orig).unwrap(),
            dist_unified.join(super::MODULES).join("mf.dll")
        );

        // Hot-switch back to i386-only: 64-bit Wine symlinks go, regular files stay.
        super::link_modules(&dist_i386, &windows).unwrap();
        assert!(
            windows
                .join("system32/ntdll.dll")
                .symlink_metadata()
                .is_err()
        );
        assert!(
            !sys32_custom
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&sys32_custom).unwrap(), b"game-regular-64");
        assert_eq!(std::fs::read(&wow_mfc).unwrap(), b"game-regular-32");
        assert_eq!(
            std::fs::read_link(&xa2_orig).unwrap(),
            dist_i386.join(super::MODULES).join("xaudio2_7.dll")
        );
        assert_eq!(
            std::fs::read_link(&mf_orig).unwrap(),
            dist_i386.join(super::MODULES).join("mf.dll")
        );

        std::fs::remove_dir_all(&root).unwrap();
    }
}

/// Walks `exe`'s imports through the modules beside it, as the loader
/// resolves them; system modules are the installation's and stay unwalked.
fn missing_import(exe: &Path, system: &Path) -> Option<String> {
    let local = exe.parent()?;
    let find = |directory: &Path, name: &str| {
        std::fs::read_dir(directory)
            .ok()?
            .flatten()
            .find(|entry| entry.file_name().eq_ignore_ascii_case(name))
            .map(|entry| entry.path())
    };
    let mut seen = std::collections::HashSet::new();
    let mut pending = vec![exe.to_owned()];
    while let Some(path) = pending.pop() {
        let image = std::fs::read(&path).ok()?;
        for module in adv_pe::Pe::parse(&image).ok()?.imports().ok()? {
            let name = module.dll.to_ascii_lowercase();
            if name.starts_with("api-ms-")
                || name.starts_with("ext-ms-")
                || !seen.insert(name.clone())
            {
                continue;
            }
            if let Some(path) = find(local, &name) {
                pending.push(path);
            } else if find(system, &name).is_none() {
                return Some(module.dll);
            }
        }
    }
    None
}

fn has_missing_dotnet_log(logs: &adv_nt::unix::WineLogCounts) -> bool {
    logs.entries.keys().any(|(level, channel, func)| {
        level == "err" && channel == "mscoree" && func == "CLRRuntimeInfo_GetRuntimeHost"
    })
}

fn imports_dotnet_entry(exe: &Path) -> bool {
    let Ok(image) = std::fs::read(exe) else {
        return false;
    };
    let Ok(pe) = adv_pe::Pe::parse(&image) else {
        return false;
    };
    let Ok(imports) = pe.imports() else {
        return false;
    };
    imports.iter().any(|module| {
        module.dll.eq_ignore_ascii_case("mscoree.dll")
            && module.imports.iter().any(|imp| {
                matches!(&imp.name, adv_pe::ImportName::Name { name, .. } if name == "_CorExeMain")
            })
    })
}

#[cfg(test)]
mod import_tests {
    use adv_pe::{Import, ImportModule, ImportName, write::DllWriter};

    fn image(name: &str, imports: &[&str]) -> Vec<u8> {
        let mut writer = DllWriter::new(name, 0x40_0000);
        let modules: Vec<ImportModule> = imports
            .iter()
            .map(|dll| ImportModule {
                dll: dll.to_string(),
                imports: vec![Import {
                    name: ImportName::Ordinal(1),
                    iat_rva: 0,
                }],
            })
            .collect();
        writer.imports(&modules).unwrap();
        writer.finish().unwrap()
    }

    fn named_image(name: &str, imports: &[(&str, &str)]) -> Vec<u8> {
        let mut writer = DllWriter::new(name, 0x40_0000);
        let modules: Vec<ImportModule> = imports
            .iter()
            .map(|(dll, func)| ImportModule {
                dll: (*dll).to_string(),
                imports: vec![Import {
                    name: ImportName::Name {
                        hint: 0,
                        name: (*func).to_string(),
                    },
                    iat_rva: 0,
                }],
            })
            .collect();
        writer.imports(&modules).unwrap();
        writer.finish().unwrap()
    }

    // spec: HOST-LIB-9
    #[test]
    fn missing_dotnet_runtime_is_detected_from_wine_logs_or_cor_entry_import() {
        let mut logs = adv_nt::unix::WineLogCounts::default();
        assert!(!super::has_missing_dotnet_log(&logs));
        logs.entries.insert(
            (
                "fixme".into(),
                "mscoree".into(),
                "CLRRuntimeInfo_GetRuntimeHost".into(),
            ),
            1,
        );
        assert!(!super::has_missing_dotnet_log(&logs));
        logs.entries.insert(
            (
                "err".into(),
                "mscoree".into(),
                "CLRRuntimeInfo_GetRuntimeHost".into(),
            ),
            1,
        );
        assert!(super::has_missing_dotnet_log(&logs));

        let root = std::env::temp_dir().join(format!("adv-dotnet-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let managed = root.join("launcher.exe");
        std::fs::write(
            &managed,
            named_image("launcher.exe", &[("MSCOREE.DLL", "_CorExeMain")]),
        )
        .unwrap();
        let native = root.join("game.exe");
        std::fs::write(
            &native,
            named_image("game.exe", &[("kernel32.dll", "ExitProcess")]),
        )
        .unwrap();
        assert!(super::imports_dotnet_entry(&managed));
        assert!(!super::imports_dotnet_entry(&native));
        std::fs::remove_dir_all(&root).unwrap();
    }

    // spec: HOST-LIB-9
    #[test]
    fn the_missing_module_is_named_through_modules_beside_the_program() {
        let root = std::env::temp_dir().join(format!("adv-missing-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (game, system) = (root.join("game"), root.join("system32"));
        std::fs::create_dir_all(&game).unwrap();
        std::fs::create_dir_all(&system).unwrap();
        std::fs::write(system.join("kernel32.dll"), b"").unwrap();
        let exe = game.join("game.exe");
        std::fs::write(
            &exe,
            image(
                "game.exe",
                &[
                    "KERNEL32.dll",
                    "Engine.dll",
                    "api-ms-win-core-synch-l1-2-0.dll",
                ],
            ),
        )
        .unwrap();
        std::fs::write(
            game.join("engine.DLL"),
            image("engine.dll", &["kernel32.dll", "MFC42.DLL"]),
        )
        .unwrap();
        assert_eq!(
            super::missing_import(&exe, &system).as_deref(),
            Some("MFC42.DLL")
        );
        std::fs::write(system.join("mfc42.dll"), b"").unwrap();
        assert_eq!(super::missing_import(&exe, &system), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}

/// The members of a process family whose last slice only found that nothing
/// but a delivery can help them.
#[derive(Default)]
struct Standing(BTreeSet<i32>);

impl Standing {
    /// Member `id` ran a slice, after which `idle` holds its deadline if it
    /// waits. Another that waits for a delivery alone may poll memory or an
    /// object that this slice changed, and no wake reports that. So those look
    /// again, unless the slice did nothing but find `id` standing once more.
    fn after_slice(&mut self, idle: &mut BTreeMap<i32, Option<u64>>, id: i32, worked: bool) {
        let stands = idle.get(&id) == Some(&None);
        let stood = if stands {
            !self.0.insert(id)
        } else {
            self.0.remove(&id);
            false
        };
        if worked || !stood {
            idle.retain(|&pid, deadline| pid == id || deadline.is_some());
        }
    }
}

/// Select the next ready parked process in round-robin order after `cursor`,
/// wrapping around to the lowest ready PID when none strictly exceed `cursor`.
fn next_ready_pid(
    ids: &[i32],
    cursor: i32,
    idle: &BTreeMap<i32, Option<u64>>,
    now: u64,
) -> Option<i32> {
    let is_ready = |pid: &&i32| {
        idle.get(*pid)
            .is_none_or(|deadline| deadline.is_some_and(|deadline| deadline <= now))
    };
    let split = ids.partition_point(|&pid| pid <= cursor);
    ids[split..]
        .iter()
        .chain(&ids[..split])
        .find(is_ready)
        .copied()
}

#[cfg(test)]
mod scheduler_tests {
    use super::{Foreground, Standing, next_ready_pid};
    use std::collections::{BTreeMap, BTreeSet};

    // spec: WINE-UI-7 WINE-SES-12
    #[test]
    fn child_dialog_keeps_input_until_hidden_or_exited() {
        let parent = Foreground {
            presenter: 10,
            dialog: None,
        };
        let child = parent.after_slice(20, false, true);
        assert_eq!(child.id(), 20);
        assert_eq!(child.after_slice(10, true, false).id(), 20);
        assert_eq!(child.after_slice(20, false, false).id(), 10);
        assert_eq!(child.after_exit(20, 30).id(), 10);
        assert_eq!(
            child.after_exit(10, 20).after_slice(20, false, false).id(),
            20
        );
    }

    #[test]
    fn three_ready_processes_schedule_round_robin_without_starvation() {
        let mut active = 10;
        let mut parked: BTreeSet<i32> = [20, 30].into_iter().collect();
        let idle = BTreeMap::new();
        let mut scheduled = Vec::new();

        for _ in 0..9 {
            scheduled.push(active);
            let cursor = active;
            let ids: Vec<i32> = parked.iter().copied().collect();
            let next = next_ready_pid(&ids, cursor, &idle, 0).expect("another process is ready");
            parked.remove(&next);
            parked.insert(active);
            active = next;
        }

        assert_eq!(scheduled, vec![10, 20, 30, 10, 20, 30, 10, 20, 30]);
    }

    // spec: PROC-CLOCK-6
    #[test]
    fn a_member_that_may_have_stored_makes_the_standing_ones_look_again() {
        let mut idle = BTreeMap::new();
        let mut standing = Standing::default();
        let mut slice = |idle: &mut BTreeMap<_, _>, id, deadline, worked| {
            idle.insert(id, deadline);
            standing.after_slice(idle, id, worked);
            idle.keys().copied().collect::<Vec<i32>>()
        };
        // 20 may have stored what 10 polls for in the slice that ends in its
        // own first stand, and the other way round.
        assert_eq!(slice(&mut idle, 10, None, true), [10]);
        assert_eq!(slice(&mut idle, 20, None, false), [20]);
        // Looking again in vain wakes nobody, so both come to rest.
        assert_eq!(slice(&mut idle, 10, None, false), [10, 20]);
        assert_eq!(slice(&mut idle, 20, None, false), [10, 20]);
        // Work does, and members with a deadline keep it.
        assert_eq!(slice(&mut idle, 30, Some(500), false), [30]);
        assert_eq!(slice(&mut idle, 10, None, true), [10, 30]);
        assert_eq!(slice(&mut idle, 20, None, false), [10, 20, 30]);
    }

    #[test]
    fn round_robin_skips_idle_processes_until_deadline_expires() {
        let ids = [10, 20, 30];
        let mut idle = BTreeMap::new();
        idle.insert(20, Some(500));
        idle.insert(30, None);

        // With cursor=10 and now=100, 20 is waiting until 500 and 30 has no deadline -> wraps to 10.
        assert_eq!(next_ready_pid(&ids, 10, &idle, 100), Some(10));
        // Once now reaches 500, 20 becomes ready and is chosen immediately after cursor=10.
        assert_eq!(next_ready_pid(&ids, 10, &idle, 500), Some(20));
        // From cursor=20 at now=500, 30 is still idle -> wraps to 10.
        assert_eq!(next_ready_pid(&ids, 20, &idle, 500), Some(10));
        // When all parked processes are idle, none is selected.
        idle.insert(10, Some(600));
        assert_eq!(next_ready_pid(&ids, 20, &idle, 400), None);
    }
}
