//! Wine64 process: PE modules, Unix libraries, NT dispatch and shared fronts.
//!
//! A paired AMD64 application starts through this session. Drawing, mixing
//! and decoding stay in the shared `adv-device` store. Win32k system calls
//! from guest `win32u` use those same fronts.

mod clock;
mod env;
mod pacing;
mod threads;

pub use env::{build_environment_block, parse_environment_block};
pub(in crate::win64) use threads::{ThreadOp, parse_nt_timeout};

use super::jit_console;
use super::win32k64::WIN32K;
use super::wine_fronts::{DESKTOP, FRONT_CALLS, FrontCall, Fronts, PLAYBACK_DEVICE_GUID};
use super::wine_nt::{Nt, SyscallEffect, map_pe_bytes};
use super::wine_server::{Client, ServerProcess};
use adv_cpu::amd64::{GuestAddressSpace, Permissions, ScalarState, ScalarStep, ScalarStepError};
use adv_pe::{ExportTarget, Pe64Image};
use adv_unix::elf64_image::{
    self, Image as ElfImage, R_X86_64_64, R_X86_64_GLOB_DAT, R_X86_64_JUMP_SLOT, R_X86_64_RELATIVE,
};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const PAGE: u64 = 4096;
// Place stacks, TEB/PEB, and thunks inside the 16 GiB LowWindow (< 0x4_0000_0000)
// so stack reads/writes take the direct-mapped JIT fast path instead of sparse TLB.
const STACK_TOP: u64 = 0x0000_0002_f000_0000;
const KUSER: u64 = 0x7ffe_0000;
const RCX: usize = 1;
const RDX: usize = 2;
const RSP: usize = 4;
const R8: usize = 8;
const R9: usize = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestArch {
    I386,
    Amd64,
}

/// A cross-architecture child process spawned by a guest session that the
/// host shell should hand off to the opposite architecture runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrossArchLaunch {
    pub arch: GuestArch,
    pub host_path: Option<PathBuf>,
    pub image_path: String,
    pub arguments: String,
    pub current_dir: String,
}

/// Extract the argument tail after the leading executable token of a Windows
/// command line (handling quoted and unquoted `argv[0]`).
pub fn command_line_arguments(command_line: &str) -> String {
    let trimmed = command_line.trim_start();
    if trimmed.is_empty() {
        return String::new();
    }
    let rest = if let Some(after_open) = trimmed.strip_prefix('"') {
        match after_open.find('"') {
            Some(end) => &after_open[end + 1..],
            None => "",
        }
    } else {
        match trimmed.find(|c: char| c.is_ascii_whitespace()) {
            Some(end) => &trimmed[end..],
            None => "",
        }
    };
    rest.trim_start().to_string()
}

#[derive(Clone, Debug)]
pub struct WineOutcome {
    pub exit: u32,
    pub instructions: u64,
    pub dist: PathBuf,
    pub presented: u64,
    pub missing: Vec<String>,
    pub backend: &'static str,
    /// Why execution stopped when a frame or wall-clock limit applies.
    pub stop_reason: Option<&'static str>,
    /// Cross-architecture child process (Win64 -> Win32) to hand off to the shell.
    pub handoff: Option<CrossArchLaunch>,
}

/// Session options shared by the Wine64 CLI and runtime entry points.
///
/// Fields reserved for parallel work (`cdroms`, `install_dir`, disk cache)
/// stay here so callers can plumb them without reshaping the API again.
#[derive(Clone, Debug, Default)]
pub struct Wine64Options {
    /// Stop once this many guest frames have been presented.
    pub frames: Option<u64>,
    /// Read-only disc images as `(drive letter, image path)`.
    pub cdroms: Vec<(char, PathBuf)>,
    /// Host folder backing guest `C:\Program Files`.
    pub install_dir: Option<PathBuf>,
    /// Allow startup clock-poll and Ctrl time skip (PROC-CLOCK-1).
    pub time_skip: bool,
    /// Persist AMD64 JIT blocks under `data_dir` when true.
    pub code_cache: bool,
    /// Artifact / cache root (`--data-dir`); `None` keeps the disk cache off.
    pub data_dir: Option<PathBuf>,
    /// Extra allowlisted `NAME=value` pairs merged into the initial guest block.
    pub guest_env: Vec<(String, String)>,
}

impl Wine64Options {
    /// Defaults used when a caller only supplies the historical positional args.
    pub fn legacy(limit: Option<Duration>) -> Self {
        let _ = limit;
        Self {
            time_skip: true,
            code_cache: true,
            ..Self::default()
        }
    }
}

pub fn dist_ready(dist: &Path) -> bool {
    dist.join("lib/wine/x86_64-windows/ntdll.dll").is_file()
        && dist.join("lib/wine/x86_64-unix/ntdll.so").is_file()
        && dist.join("lib/wine/x86_64-unix/win32u.so").is_file()
}

/// Win32 Wine layout used by the i386 player. Requires the same class of
/// PE + Unix pair as [`dist_ready`], plus `apisetschema.dll` which session
/// startup loads with ntdll.
pub fn win32_dist_ready(dist: &Path) -> bool {
    dist.join("lib/wine/i386-windows/ntdll.dll").is_file()
        && dist
            .join("lib/wine/i386-windows/apisetschema.dll")
            .is_file()
        && dist.join("lib/wine/i386-unix/ntdll.so").is_file()
        && dist.join("lib/wine/i386-unix/win32u.so").is_file()
}

/// Resolves `--wine DIST` for a guest architecture.
///
/// Accepted layouts (first complete match wins):
/// - `DIST` itself when it holds the architecture's modules (single-arch or
///   Wine multiarch with both `i386-*` and `x86_64-*` under `lib/wine`)
/// - `DIST/win64`, `DIST/x86_64`, or `DIST/amd64` for AMD64
/// - `DIST/win32` or `DIST/i386` for Win32
///
/// A partial root (for example only a stub `ntdll.dll`) does not shadow a
/// complete subtree. Existing single-arch installations keep working.
pub fn resolve_wine_dist(dist: &Path, amd64: bool) -> Option<PathBuf> {
    let subdirs: &[&str] = if amd64 {
        &["win64", "x86_64", "amd64"]
    } else {
        &["win32", "i386"]
    };
    let ready = if amd64 { dist_ready } else { win32_dist_ready };
    if ready(dist) {
        return Some(dist.to_path_buf());
    }
    for name in subdirs {
        let candidate = dist.join(name);
        if ready(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Maximum UTF-16 units (including the terminating NUL) for a Wine64
/// `RTL_USER_PROCESS_PARAMETERS` command line written into the PEB block.
pub const WINE64_COMMAND_LINE_WCHAR_LIMIT: usize = 1024;

#[cfg(all(
    target_arch = "aarch64",
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )
))]
fn new_jit_engine(
    jit: bool,
    options: &Wine64Options,
) -> io::Result<Option<adv_cpu::amd64_jit::Amd64BlockEngine>> {
    if jit {
        let engine = jit_console::new_block_engine()?.with_detailed_counters(false);
        let engine = if options.code_cache {
            if let Some(dir) = &options.data_dir {
                engine.with_disk_cache(dir.join("artifacts/amd64-code"))
            } else {
                engine
            }
        } else {
            engine.with_code_cache(false)
        };
        Ok(Some(engine))
    } else {
        Ok(None)
    }
}

#[cfg(not(all(
    target_arch = "aarch64",
    any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )
)))]
fn new_jit_engine(jit: bool, options: &Wine64Options) -> io::Result<Option<()>> {
    // Unsupported hosts keep the interpreter so the shared JIT default still
    // starts a session; reports name the backend that ran.
    let _ = (jit, options);
    Ok(None)
}

pub struct WineMessageBox {
    pub caption: String,
    pub text: String,
    pub flags: u32,
}

pub(super) fn message_string(memory: &GuestAddressSpace, ptr: u64, wide: bool) -> Option<String> {
    message_string_cp(memory, ptr, wide, 932)
}

pub(super) fn message_string_cp(
    memory: &GuestAddressSpace,
    ptr: u64,
    wide: bool,
    codepage: u32,
) -> Option<String> {
    if ptr == 0 {
        return Some(String::new());
    }
    let mut bytes = Vec::new();
    let stride = if wide { 2 } else { 1 };
    for i in 0..32768 {
        let mut unit = [0; 2];
        memory
            .read(ptr.checked_add(i * stride)?, &mut unit[..stride as usize])
            .ok()?;
        if unit == [0; 2] {
            return Some(if wide {
                let units: Vec<_> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_le_bytes)
                    .collect();
                String::from_utf16_lossy(&units)
            } else {
                adv_os::nls::Codec::new(codepage).decode(&bytes)
            });
        }
        bytes.extend_from_slice(&unit[..stride as usize]);
    }
    None
}

pub enum WineHostEvent {
    MessageBoxResult(u32),
    Dialog(adv_device::ui::DialogEvent),
    FocusLost,
    Input {
        message: u32,
        wparam: u32,
        lparam: u32,
    },
    Close,
}

pub struct WineHostBridge {
    pub dialogs: Option<std::sync::mpsc::Sender<WineMessageBox>>,
    pub dialog_sets: Option<std::sync::mpsc::Sender<adv_device::ui::DialogSet>>,
    pub audio: Option<std::sync::mpsc::Sender<adv_device::AudioStream>>,
    pub frames: std::sync::mpsc::SyncSender<(u32, u32, Vec<u8>)>,
    pub events: std::sync::mpsc::Receiver<WineHostEvent>,
    pub wake: Box<dyn Fn() + Send>,
    pub codepage: Option<u32>,
    /// Command line after the image path (`GetCommandLineW`); empty uses the path alone.
    pub arguments: Option<String>,
    /// Optional host close signal observed by blocking graphics waits (e.g. Present).
    pub closed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    #[cfg(feature = "gpu")]
    pub display_gpu: Option<adv_device::gpu::Gpu>,
}

pub fn run_wine(
    exe: &Path,
    dist: &Path,
    prefix: &Path,
    limit: Duration,
    jit: bool,
) -> io::Result<WineOutcome> {
    run_wine_with_host(exe, dist, prefix, Some(limit), jit, None)
}

pub fn run_wine_with_host(
    exe: &Path,
    dist: &Path,
    prefix: &Path,
    limit: Option<Duration>,
    jit: bool,
    host: Option<WineHostBridge>,
) -> io::Result<WineOutcome> {
    run_wine_with_capture(exe, dist, prefix, limit, jit, host).0
}

pub type CapturedFrame = (u32, u32, Vec<u8>);

pub fn run_wine_with_capture(
    exe: &Path,
    dist: &Path,
    prefix: &Path,
    limit: Option<Duration>,
    jit: bool,
    host: Option<WineHostBridge>,
) -> (io::Result<WineOutcome>, Option<CapturedFrame>) {
    run_wine_with_options(
        exe,
        dist,
        prefix,
        limit,
        jit,
        host,
        &Wine64Options::legacy(limit),
    )
}

/// Wine64 entry that applies CLI session options (frames, env, time skip, …).
pub fn run_wine_with_options(
    exe: &Path,
    dist: &Path,
    prefix: &Path,
    limit: Option<Duration>,
    jit: bool,
    host: Option<WineHostBridge>,
    options: &Wine64Options,
) -> (io::Result<WineOutcome>, Option<CapturedFrame>) {
    let mut captured = None;
    let res = run_wine_inner(
        exe,
        (dist, prefix),
        limit,
        jit,
        host,
        options,
        &mut captured,
    );
    (res, captured)
}

fn run_wine_inner(
    exe: &Path,
    (dist, prefix): (&Path, &Path),
    limit: Option<Duration>,
    jit: bool,
    mut host: Option<WineHostBridge>,
    options: &Wine64Options,
    captured: &mut Option<CapturedFrame>,
) -> io::Result<WineOutcome> {
    let profile_enabled = WallProfile::from_env().is_some();
    super::wine_fronts::set_d3d_draw_profile_enabled(profile_enabled);
    if !dist_ready(dist) {
        return Err(unsupported(
            "Wine64 distribution is missing PE modules or Unix libraries",
        ));
    }
    fs::create_dir_all(prefix.join("drive_c/windows/system32"))?;
    let windows = dist.join("lib/wine/x86_64-windows");
    fs::create_dir_all(prefix.join("drive_c/users/Player/AppData/LocalLow"))?;
    fs::create_dir_all(prefix.join("drive_c/users/Player/AppData/Local"))?;
    fs::create_dir_all(prefix.join("drive_c/users/Player/AppData/Roaming"))?;
    fs::create_dir_all(prefix.join("drive_c/users/Player/Documents"))?;
    fs::create_dir_all(prefix.join("drive_c/windows/temp"))?;
    seed_prefix_registry(prefix)?;
    populate_system32(prefix, &windows)?;
    copy_exe(prefix, exe)?;

    let codepage = host
        .as_ref()
        .and_then(|bridge| bridge.codepage)
        .unwrap_or_else(|| crate::codepage::detect_file(exe).unwrap_or(932));
    let started_all = Instant::now();
    let initial_name = exe
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("app.exe")
        .to_string();
    let initial_image = format!("C:\\{initial_name}");
    let command_line = match host
        .as_ref()
        .and_then(|bridge| bridge.arguments.as_deref())
        .filter(|arguments| !arguments.is_empty())
    {
        Some(arguments) => {
            let line = format!("{initial_image} {arguments}");
            // Include the terminating NUL that write_unicode_at stores.
            if line.encode_utf16().count() + 1 > WINE64_COMMAND_LINE_WCHAR_LIMIT {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Wine64 --arguments is too long: command line exceeds {WINE64_COMMAND_LINE_WCHAR_LIMIT} UTF-16 units"
                    ),
                ));
            }
            line
        }
        None => initial_image.clone(),
    };
    let environment = Some(build_environment_block(&options.guest_env)?);
    let mut launch = super::wine_nt::SpawnedProcess {
        arch: GuestArch::Amd64,
        host_path: Some(exe.to_path_buf()),
        exe_bytes: fs::read(exe)?,
        exe_name: initial_name,
        image_path: initial_image,
        command_line,
        current_dir: r"C:\".to_string(),
        environment,
    };
    let mut total_retired = 0u64;
    let mut total_presented = 0u64;
    let mut all_missing: Vec<String> = Vec::new();
    let mut final_backend = if jit { "jit" } else { "interpreter" };
    let mut final_exit = 0u32;

    for _hop in 0..8 {
        let remaining_limit = limit.map(|l| l.saturating_sub(started_all.elapsed()));
        #[cfg(all(
            target_arch = "aarch64",
            any(
                target_os = "linux",
                target_os = "android",
                target_os = "macos",
                target_os = "ios"
            )
        ))]
        let jit_engine = new_jit_engine(jit, options)?.map(|e| {
            e.with_profile(profile_enabled)
                .with_background_compilation()
        });
        #[cfg(not(all(
            target_arch = "aarch64",
            any(
                target_os = "linux",
                target_os = "android",
                target_os = "macos",
                target_os = "ios"
            )
        )))]
        let jit_engine = new_jit_engine(jit, options)?;
        let backend = if jit_engine.is_some() {
            "jit"
        } else {
            "interpreter"
        };
        final_backend = backend;
        let server = ServerProcess::start(dist, prefix)?;
        let mut client = Client::connect(server.shared(), &server.socket_dir)?;

        let exe_image = Pe64Image::parse(&launch.exe_bytes).map_err(invalid_pe)?;
        let ntdll_bytes = fs::read(windows.join("ntdll.dll"))?;
        let ntdll_image = Pe64Image::parse(&ntdll_bytes).map_err(invalid_pe)?;

        let mut memory = if jit_engine.is_some() {
            GuestAddressSpace::new_windowed(1_048_576)
        } else {
            GuestAddressSpace::new(1_048_576)
        };
        let map_rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        memory
            .map_zeroed(KUSER, PAGE * 2, map_rw)
            .map_err(map_error)?;
        memory
            .write(KUSER + 0x26c, &10u32.to_le_bytes())
            .map_err(map_error)?;
        // SharedUserData SystemCall stays clear so Wine x64 stubs use SYSCALL.

        let ntdll_base = ntdll_image.headers().image_base;
        map_pe_bytes(&mut memory, &ntdll_image, ntdll_base, &ntdll_bytes)
            .map_err(io::Error::other)?;
        let exe_base = exe_image.headers().image_base;
        map_pe_bytes(&mut memory, &exe_image, exe_base, &launch.exe_bytes)
            .map_err(io::Error::other)?;

        // Keep the thunk page below the committed stack.
        let thunk_base = STACK_TOP - 0x40_0000;
        memory
            .map_zeroed(
                thunk_base,
                0x10_0000,
                Permissions {
                    read: true,
                    write: false,
                    execute: true,
                },
            )
            .map_err(map_error)?;

        let mut nt = Nt::new(prefix.to_path_buf(), dist.join("lib/wine/x86_64-windows"));
        if let Some(root) = exe
            .canonicalize()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf))
        {
            nt.set_game_root(root);
        }
        let mut session = Session {
            memory,
            thunks: Thunks::new(thunk_base),
            modules: HashMap::new(),
            windows: windows.clone(),
            unix: dist.join("lib/wine/x86_64-unix"),
            nt,
            media: super::wine_media::WineMedia::new(),
            audio: super::wine_audio::WineAudio::new(),
            fronts: None,
            front_thunks: HashMap::new(),
            co_create_trampoline: None,
            mf_session_trampoline: None,
            crt_stub_cursor: None,
            mf_session_get_service_vtbl: None,
            mf_session_get_service_orig: None,
            active_video_renderer: None,
            mf_scratch: None,
            syscall_thunk: 0,
            unix_thunk: 0,
            callback_return_thunk: 0,
            peb: 0,
            teb: 0,
            limit: remaining_limit,
            frame_limit: options.frames,
            time_skip: options.time_skip,
            stop_reason: None,
            family_has_child: false,
            retired: 0,
            front_scan_count: 0,
            elf_next: 0x0000_7f00_0000_0000,
            host_sysv: HashMap::new(),
            seh: super::seh::FunctionTableRegistry::default(),
            exe_name: launch.exe_name.clone(),
            codepage,
            host: host.take(),
            last_sent_present: 0,
            last_dialog_set: adv_device::ui::DialogSet::default(),
            last_dialog_refresh: None,
            pending_dialog_events: std::collections::VecDeque::new(),
            dialog_dirty: false,
            in_dialog_refresh: false,
            host_closed: false,
            profile: WallProfile::from_env(),
            #[cfg(all(
                target_arch = "aarch64",
                any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "macos",
                    target_os = "ios"
                )
            ))]
            jit: jit_engine,
        };
        if let Some(install_dir) = options.install_dir.as_ref() {
            std::fs::create_dir_all(install_dir)?;
            session.nt.set_install_dir(install_dir.clone());
        }
        for &(letter, ref image) in &options.cdroms {
            session.nt.mount_cdrom(letter, image, codepage)?;
        }
        session.syscall_thunk = session.thunks.alloc(Thunk::Syscall)?;
        session.unix_thunk = session.thunks.alloc(Thunk::UnixCall)?;
        session.callback_return_thunk = session.thunks.alloc(Thunk::CallbackReturn)?;
        session
            .memory
            .write(KUSER + 0x1000, &session.syscall_thunk.to_le_bytes())
            .map_err(map_error)?;
        session.register_front_thunks()?;
        session.add_module("ntdll.dll", ntdll_base, &ntdll_image)?;
        session.add_module(&session.exe_name.clone(), exe_base, &exe_image)?;
        session.register_module_pdata(ntdll_base, &ntdll_image);
        session.register_module_pdata(exe_base, &exe_image);
        session.nt.note_image(ntdll_base, "ntdll.dll");
        session.nt.note_image(exe_base, &session.exe_name.clone());
        if let Ok(file) = fs::File::open(session.windows.join("ntdll.dll")) {
            session.nt.record_bootstrap_image(
                ntdll_base,
                u64::from(ntdll_image.mapped_size()),
                &file,
            );
        }
        if let Ok(file) = fs::File::open(exe) {
            session
                .nt
                .record_bootstrap_image(exe_base, u64::from(exe_image.mapped_size()), &file);
        }
        session.patch_dispatchers(ntdll_base, &ntdll_image)?;
        session.install_process_with_params(exe_base, client.pid, client.tid, &launch)?;
        let apiset_path = session.windows.join("apisetschema.dll");
        if apiset_path.is_file() {
            let bytes = fs::read(&apiset_path)?;
            session.install_api_set_map(&bytes)?;
        }
        session.install_fronts()?;
        session.hook_front_exports("ntdll.dll", ntdll_base, &ntdll_image)?;
        #[cfg(feature = "gpu")]
        let native_present = session
            .host
            .as_ref()
            .is_some_and(|host| host.display_gpu.is_some());
        if let Some(fronts) = session.fronts.as_mut() {
            fronts.set_codepage(codepage);
            fronts.configure_fonts(exe, dist, prefix);
            #[cfg(feature = "gpu")]
            fronts.set_native_present(native_present);
        }
        session.load_unix_libraries()?;
        session
            .nt
            .note_unix("winegstreamer", super::wine_media::WINEGSTREAMER_UNIXLIB);
        let _ = client.seed_locale(codepage);
        client.init_process_done(session.teb, session.peb)?;

        let ldr = session.export(ntdll_base, &ntdll_image, "LdrInitializeThunk")?;
        let rtl = session.export(ntdll_base, &ntdll_image, "RtlUserThreadStart")?;
        let entry = exe_base + u64::from(exe_image.headers().entry_rva);
        let run = session.start_thread(ldr, rtl, entry, Some(client));
        if let Some(fronts) = session.fronts.as_mut()
            && fronts.presented() > 0
        {
            *captured = fronts.readback_primary_bgra(&session.memory);
        }
        total_retired = total_retired.saturating_add(session.retired);
        total_presented =
            total_presented.saturating_add(session.fronts.as_ref().map_or(0, Fronts::presented));
        for name in &session.nt.missing {
            if !all_missing.contains(name) {
                all_missing.push(name.clone());
            }
        }
        let host_closed = session.host_closed;
        let hop_stop = session.stop_reason;
        host = session.host.take();
        let next_child = session.nt.take_spawned_process();
        drop(server);
        let exit = run?;
        final_exit = exit;
        if hop_stop == Some("frame_limit") {
            return Ok(WineOutcome {
                exit: final_exit,
                instructions: total_retired,
                dist: dist.to_path_buf(),
                presented: total_presented,
                missing: all_missing,
                backend: final_backend,
                stop_reason: hop_stop,
                handoff: None,
            });
        }
        if !host_closed && let Some(child) = next_child {
            if child.arch == GuestArch::I386 {
                return Ok(WineOutcome {
                    exit: final_exit,
                    instructions: total_retired,
                    dist: dist.to_path_buf(),
                    presented: total_presented,
                    missing: all_missing,
                    backend: final_backend,
                    stop_reason: None,
                    handoff: Some(CrossArchLaunch {
                        arch: GuestArch::I386,
                        host_path: child.host_path,
                        image_path: child.image_path,
                        arguments: command_line_arguments(&child.command_line),
                        current_dir: child.current_dir,
                    }),
                });
            }
            launch = child;
            if launch.environment.is_none() {
                launch.environment = Some(build_environment_block(&options.guest_env)?);
            }
            continue;
        }
        break;
    }
    Ok(WineOutcome {
        exit: final_exit,
        instructions: total_retired,
        dist: dist.to_path_buf(),
        presented: total_presented,
        missing: all_missing,
        backend: final_backend,
        stop_reason: None,
        handoff: None,
    })
}

struct Session {
    memory: GuestAddressSpace,
    thunks: Thunks,
    modules: HashMap<String, Module>,
    windows: PathBuf,
    unix: PathBuf,
    nt: Nt,
    media: super::wine_media::WineMedia,
    audio: super::wine_audio::WineAudio,
    fronts: Option<Fronts>,
    front_thunks: HashMap<FrontCall, u64>,
    co_create_trampoline: Option<u64>,
    mf_session_trampoline: Option<u64>,
    crt_stub_cursor: Option<(u64, u64)>,
    mf_session_get_service_vtbl: Option<u64>,
    mf_session_get_service_orig: Option<u64>,
    active_video_renderer: Option<u64>,
    mf_scratch: Option<u64>,
    syscall_thunk: u64,
    unix_thunk: u64,
    callback_return_thunk: u64,
    peb: u64,
    teb: u64,
    limit: Option<Duration>,
    frame_limit: Option<u64>,
    time_skip: bool,
    stop_reason: Option<&'static str>,
    /// Once a child process handle exists, Ctrl time skip stays off (PROC-CLOCK-2).
    family_has_child: bool,
    retired: u64,
    front_scan_count: usize,
    elf_next: u64,
    host_sysv: HashMap<u64, String>,
    seh: super::seh::FunctionTableRegistry,
    exe_name: String,
    codepage: u32,
    host: Option<WineHostBridge>,
    last_sent_present: u64,
    last_dialog_set: adv_device::ui::DialogSet,
    last_dialog_refresh: Option<Instant>,
    pending_dialog_events: std::collections::VecDeque<adv_device::ui::DialogEvent>,
    dialog_dirty: bool,
    in_dialog_refresh: bool,
    host_closed: bool,
    profile: Option<WallProfile>,
    #[cfg(all(
        target_arch = "aarch64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos",
            target_os = "ios"
        )
    ))]
    jit: Option<adv_cpu::amd64_jit::Amd64BlockEngine>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrontBucket {
    D3dDraw,
    Present,
    Other,
}

fn front_bucket(call: FrontCall) -> FrontBucket {
    use FrontCall::*;
    match call {
        DevPresent | ChainPresent => FrontBucket::Present,
        D3dCreate9
        | D3dCreate9Ex
        | D3dQuery
        | D3dAddRef
        | D3dRelease
        | D3dAdapterCount
        | D3dAdapterModeCount
        | D3dEnumAdapterModes
        | D3dAdapterDisplayMode
        | D3dAdapterDisplayModeEx
        | D3dGetAdapterLuid
        | D3dCheckDeviceType
        | D3dCheckDeviceFormat
        | D3dCheckDeviceMultiSampleType
        | D3dCheckDepthStencilMatch
        | D3dCheckDeviceFormatConversion
        | D3dGetDeviceCaps
        | D3dCreateDevice
        | D3dCreateDeviceEx
        | DevQuery
        | DevAddRef
        | DevRelease
        | DevGetDirect3D
        | DevGetDeviceCaps
        | DevGetDisplayMode
        | DevGetCreationParameters
        | DevCreateAdditionalChain
        | DevGetSwapChain
        | DevCountSwapChains
        | ChainQuery
        | ChainAddRef
        | ChainRelease
        | ChainGetBackBuffer
        | ChainGetDisplayMode
        | ChainGetDevice
        | ChainGetPresentParameters
        | DevGetBackBuffer
        | DevCreateUnsupportedTarget
        | DevSetRenderTarget
        | DevGetRenderTarget
        | DevSetDepthStencil
        | DevGetDepthStencil
        | DevCreateOffscreen
        | DevStretchRect
        | DevColorFill
        | DevUpdateSurface
        | DevReadback
        | SurfQuery
        | SurfAddRef
        | SurfRelease
        | SurfGetDevice
        | SurfGetType
        | SurfGetDesc
        | SurfLockRect
        | SurfUnlockRect
        | SurfGetDc
        | SurfReleaseDc
        | DevSetRenderState
        | DevGetRenderState
        | DevSetScissor
        | DevGetScissor
        | DevBeginScene
        | DevEndScene
        | DevClear
        | DevTestCooperativeLevel
        | DevReset
        | DevSetViewport
        | DevGetViewport
        | DevCreateTexture
        | DevUpdateTexture
        | DevCreateVertexBuffer
        | DevCreateIndexBuffer
        | DevCreateRenderTarget
        | DevSetTransform
        | DevGetTransform
        | DevSetTexture
        | DevGetTexture
        | DevSetTextureStageState
        | DevGetTextureStageState
        | DevSetSamplerState
        | DevGetSamplerState
        | DevSetFvf
        | DevGetFvf
        | DevSetStreamSource
        | DevGetStreamSource
        | DevSetIndices
        | DevGetIndices
        | DevCreateVertexDeclaration
        | DevSetVertexDeclaration
        | DevGetVertexDeclaration
        | DevCreateVertexShader
        | DevSetVertexShader
        | DevGetVertexShader
        | DevCreatePixelShader
        | DevSetPixelShader
        | DevGetPixelShader
        | DevDrawPrimitive
        | DevDrawIndexedPrimitive
        | DevDrawPrimitiveUp
        | DevDrawIndexedPrimitiveUp
        | TexQuery
        | TexAddRef
        | TexRelease
        | TexGetDevice
        | TexGetType
        | TexGetLevelCount
        | TexGetLevelDesc
        | TexGetSurfaceLevel
        | TexLockRect
        | TexUnlockRect
        | TexAddDirtyRect
        | BufQuery
        | BufAddRef
        | BufRelease
        | BufGetDevice
        | BufGetType
        | BufLock
        | BufUnlock
        | BufGetDesc => FrontBucket::D3dDraw,
        _ => FrontBucket::Other,
    }
}

#[derive(Default)]
struct ProfileCounters {
    jit_ns: u64,
    compile_ns: u64,
    jit_slices: u64,
    d3d_draw_ns: u64,
    present_ns: u64,
    present_copy_ns: u64,
    present_copy_calls: u64,
    front_other_ns: u64,
    syscall_ns: u64,
    syscalls: u64,
    services: HashMap<(&'static str, Option<u32>), u64>,
    interp_ns: u64,
    interp_steps: u64,
    sleep_ns: u64,
    front_calls: HashMap<FrontCall, (u64, u64)>,
}

impl ProfileCounters {
    fn clear(&mut self) {
        self.jit_ns = 0;
        self.compile_ns = 0;
        self.jit_slices = 0;
        self.d3d_draw_ns = 0;
        self.present_ns = 0;
        self.present_copy_ns = 0;
        self.present_copy_calls = 0;
        self.front_other_ns = 0;
        self.syscall_ns = 0;
        self.syscalls = 0;
        self.services.clear();
        self.interp_ns = 0;
        self.interp_steps = 0;
        self.sleep_ns = 0;
        self.front_calls.clear();
    }

    fn format_line(&self, label: &str, wall_ns: u64, retired: u64, presented: u64) -> String {
        let wall_s = (wall_ns as f64 / 1e9).max(1e-6);
        let ms = |ns: u64| ns as f64 / 1e6;
        let pct = |ns: u64| (ns as f64 * 100.0) / (wall_ns.max(1) as f64);
        let accounted = self
            .jit_ns
            .saturating_add(self.d3d_draw_ns)
            .saturating_add(self.present_ns)
            .saturating_add(self.front_other_ns)
            .saturating_add(self.syscall_ns)
            .saturating_add(self.interp_ns)
            .saturating_add(self.sleep_ns);
        let other_ns = wall_ns.saturating_sub(accounted);
        let mut top: Vec<(FrontCall, u64, u64)> = self
            .front_calls
            .iter()
            .map(|(&call, &(cnt, ns))| (call, cnt, ns))
            .collect();
        top.sort_by_key(|a| std::cmp::Reverse(a.2));
        let top_str: Vec<String> = top
            .into_iter()
            .take(5)
            .map(|(call, cnt, ns)| format!("{call:?}:{:.1}ms({cnt})", ms(ns)))
            .collect();
        format!(
            "[win64-profile] {label} wall={:.0}ms fps={:.1} pres={presented} ret={:.1}M/s | jit={:.1}ms({:.1}%,compile={:.1}ms) d3d={:.1}ms({:.1}%) pres={:.1}ms({:.1}%,copy={:.1}ms/{}) front={:.1}ms({:.1}%) sys={:.1}ms({:.1}%,n={}) interp={:.1}ms({:.1}%,n={}) sleep={:.1}ms({:.1}%) other={:.1}ms({:.1}%) | slices={} top_front=[{}]",
            ms(wall_ns),
            presented as f64 / wall_s,
            (retired as f64 / wall_s) / 1e6,
            ms(self.jit_ns),
            pct(self.jit_ns),
            ms(self.compile_ns),
            ms(self.d3d_draw_ns),
            pct(self.d3d_draw_ns),
            ms(self.present_ns),
            pct(self.present_ns),
            ms(self.present_copy_ns),
            self.present_copy_calls,
            ms(self.front_other_ns),
            pct(self.front_other_ns),
            ms(self.syscall_ns),
            pct(self.syscall_ns),
            self.syscalls,
            ms(self.interp_ns),
            pct(self.interp_ns),
            self.interp_steps,
            ms(self.sleep_ns),
            pct(self.sleep_ns),
            ms(other_ns),
            pct(other_ns),
            self.jit_slices,
            top_str.join(", "),
        )
    }
}

struct WallProfile {
    started: Instant,
    last_report: Instant,
    last_retired: u64,
    last_presented: u64,
    pacing: Box<pacing::Pacing>,
    win: ProfileCounters,
    total: ProfileCounters,
}

impl WallProfile {
    fn from_env() -> Option<Self> {
        let enabled =
            std::env::var_os("HITODE_WIN64_PROFILE").is_some_and(|v| !v.is_empty() && v != "0");
        if !enabled {
            return None;
        }
        let now = Instant::now();
        Some(Self {
            started: now,
            last_report: now,
            last_retired: 0,
            last_presented: 0,
            pacing: Box::default(),
            win: ProfileCounters::default(),
            total: ProfileCounters::default(),
        })
    }

    #[allow(dead_code)]
    fn record_jit(&mut self, dur: Duration, cumulative_compile: Duration) {
        let compile_ns = cumulative_compile.as_nanos() as u64;
        self.win.compile_ns += compile_ns.saturating_sub(self.total.compile_ns);
        self.total.compile_ns = compile_ns;
        let ns = dur.as_nanos() as u64;
        self.win.jit_ns = self.win.jit_ns.saturating_add(ns);
        self.win.jit_slices = self.win.jit_slices.saturating_add(1);
        self.total.jit_ns = self.total.jit_ns.saturating_add(ns);
        self.total.jit_slices = self.total.jit_slices.saturating_add(1);
    }

    fn record_front(&mut self, call: FrontCall, dur: Duration) {
        let ns = dur.as_nanos() as u64;
        let bucket = front_bucket(call);
        for c in [&mut self.win, &mut self.total] {
            match bucket {
                FrontBucket::D3dDraw => c.d3d_draw_ns = c.d3d_draw_ns.saturating_add(ns),
                FrontBucket::Present => c.present_ns = c.present_ns.saturating_add(ns),
                FrontBucket::Other => c.front_other_ns = c.front_other_ns.saturating_add(ns),
            }
            let entry = c.front_calls.entry(call).or_insert((0, 0));
            entry.0 = entry.0.saturating_add(1);
            entry.1 = entry.1.saturating_add(ns);
        }
    }

    fn record_present_copy(&mut self, dur: Duration) {
        let ns = dur.as_nanos() as u64;
        for c in [&mut self.win, &mut self.total] {
            c.present_ns = c.present_ns.saturating_add(ns);
            c.present_copy_ns = c.present_copy_ns.saturating_add(ns);
            c.present_copy_calls = c.present_copy_calls.saturating_add(1);
        }
    }

    fn record_syscall(&mut self, dur: Duration) {
        let ns = dur.as_nanos() as u64;
        for c in [&mut self.win, &mut self.total] {
            c.syscall_ns = c.syscall_ns.saturating_add(ns);
            c.syscalls = c.syscalls.saturating_add(1);
        }
    }

    fn record_interp(&mut self, dur: Duration) {
        let ns = dur.as_nanos() as u64;
        for c in [&mut self.win, &mut self.total] {
            c.interp_ns = c.interp_ns.saturating_add(ns);
            c.interp_steps = c.interp_steps.saturating_add(1);
        }
    }

    fn record_sleep(&mut self, dur: Duration) {
        let ns = dur.as_nanos() as u64;
        self.win.sleep_ns = self.win.sleep_ns.saturating_add(ns);
        self.total.sleep_ns = self.total.sleep_ns.saturating_add(ns);
    }

    fn maybe_report(&mut self, retired: u64, presented: u64) {
        let now = Instant::now();
        self.pacing.observe(now, presented, &self.total);
        let elapsed = now.duration_since(self.last_report);
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let wall_ns = elapsed.as_nanos() as u64;
        let d_ret = retired.saturating_sub(self.last_retired);
        let d_pres = presented.saturating_sub(self.last_presented);
        eprintln!("{}", self.win.format_line("1s", wall_ns, d_ret, d_pres));
        self.pacing.report_window();
        let mut services: Vec<_> = self
            .win
            .services
            .iter()
            .map(|(&name, &count)| (count, name))
            .collect();
        services.sort_unstable_by(|a, b| b.cmp(a));
        services.truncate(6);
        eprintln!("[win64-services] {services:?}");
        self.last_report = Instant::now();
        self.last_retired = retired;
        self.last_presented = presented;
        self.win.clear();
    }

    fn report_total(&self, retired: u64, presented: u64) {
        let wall_ns = self.started.elapsed().as_nanos() as u64;
        eprintln!(
            "{}",
            self.total.format_line("TOTAL", wall_ns, retired, presented)
        );
        self.pacing.report_total();
    }
}

struct Module {
    exports: HashMap<String, u64>,
}

#[derive(Clone, Copy, Debug)]
enum Thunk {
    Syscall,
    UnixCall,
    Front(FrontCall),
    CrtMemmove { fallback: u64 },
    CrtMemset { fallback: u64 },
    MfCopyImage { fallback: u64 },
    ReturnZero,
    CallbackReturn,
}

enum RunStop {
    Exited(u32),
    HitStop(u64),
}

enum DispatchStep {
    Continue,
    Yield,
    Exit(u32),
}

struct Thunks {
    base: u64,
    next: u64,
    slots: HashMap<u64, Thunk>,
}

impl Thunks {
    fn new(base: u64) -> Self {
        Self {
            base,
            next: 0,
            slots: HashMap::new(),
        }
    }
    fn alloc(&mut self, thunk: Thunk) -> io::Result<u64> {
        let va = self.base + self.next * 8;
        self.next += 1;
        if self.next * 8 >= 0x10_0000 {
            return Err(unsupported("Win64 thunk table exhausted"));
        }
        self.slots.insert(va, thunk);
        Ok(va)
    }
    fn lookup(&self, rip: u64) -> Option<Thunk> {
        self.slots.get(&rip).copied()
    }
}

impl Session {
    fn add_module(&mut self, name: &str, base: u64, image: &Pe64Image<'_>) -> io::Result<()> {
        let mut exports = HashMap::new();
        for export in image.exports().map_err(invalid_pe)? {
            let address = match export.target {
                ExportTarget::Rva(rva) => base + u64::from(rva),
                ExportTarget::Forwarder(_) => continue,
            };
            if let Some(export_name) = export.name {
                exports.insert(export_name, address);
            }
        }
        self.modules
            .insert(name.to_ascii_lowercase(), Module { exports });
        Ok(())
    }

    fn export(&self, base: u64, image: &Pe64Image<'_>, name: &str) -> io::Result<u64> {
        image
            .exports()
            .map_err(invalid_pe)?
            .into_iter()
            .find(|export| export.name.as_deref() == Some(name))
            .and_then(|export| match export.target {
                ExportTarget::Rva(rva) => Some(base + u64::from(rva)),
                ExportTarget::Forwarder(_) => None,
            })
            .ok_or_else(|| unsupported(&format!("ntdll export {name} is missing")))
    }

    fn patch_dispatchers(&mut self, base: u64, image: &Pe64Image<'_>) -> io::Result<()> {
        let syscall = self.export(base, image, "__wine_syscall_dispatcher")?;
        let unix = self.export(base, image, "__wine_unix_call_dispatcher")?;
        self.memory
            .write(syscall, &self.syscall_thunk.to_le_bytes())
            .map_err(map_error)?;
        self.memory
            .write(unix, &self.unix_thunk.to_le_bytes())
            .map_err(map_error)?;
        if let Ok(handle) = self.export(base, image, "__wine_unixlib_handle") {
            self.memory
                .write(handle, &1u64.to_le_bytes())
                .map_err(map_error)?;
        }
        Ok(())
    }

    fn register_front_thunks(&mut self) -> io::Result<()> {
        let calls = FRONT_CALLS
            .iter()
            .copied()
            .chain(super::wine_fronts::graph_calls())
            .chain(super::wine_fronts::dxgi_calls());
        #[cfg(feature = "gpu")]
        let calls = calls.chain(super::wine_fronts::modern_calls());
        for call in calls {
            let va = self.thunks.alloc(Thunk::Front(call))?;
            self.front_thunks.insert(call, va);
        }
        Ok(())
    }

    #[cfg(test)]
    fn install_process(&mut self, exe_base: u64, pid: u32, tid: u32) -> io::Result<()> {
        let image_path = format!("C:\\{}", self.exe_name);
        let launch = super::wine_nt::SpawnedProcess {
            arch: GuestArch::Amd64,
            host_path: None,
            exe_bytes: Vec::new(),
            exe_name: self.exe_name.clone(),
            image_path: image_path.clone(),
            command_line: image_path,
            current_dir: r"C:\".to_string(),
            environment: None,
        };
        self.install_process_with_params(exe_base, pid, tid, &launch)
    }

    fn install_process_with_params(
        &mut self,
        exe_base: u64,
        pid: u32,
        tid: u32,
        launch: &super::wine_nt::SpawnedProcess,
    ) -> io::Result<()> {
        let stack_size = 0x20_0000;
        let stack_base = STACK_TOP;
        let stack_limit = stack_base - stack_size;
        self.memory
            .map_zeroed(
                stack_limit,
                stack_size,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .map_err(map_error)?;
        // TEB64 is 0x1838 bytes, and Wine keeps per-thread debug/aux state at TEB + 0x2000.
        // Reserve 0x4000 bytes for the TEB before PEB and process parameters.
        self.teb = stack_limit - 0x7000;
        self.peb = self.teb + 0x4000;
        let params = self.teb + 0x5000;
        for (address, size) in [(self.teb, 0x4000), (self.peb, 0x1000), (params, 0x2000)] {
            self.memory
                .map_zeroed(
                    address,
                    size,
                    Permissions {
                        read: true,
                        write: true,
                        execute: false,
                    },
                )
                .map_err(map_error)?;
        }
        write_u64(&mut self.memory, self.teb, u64::MAX)?;
        write_u64(&mut self.memory, self.teb + 0x08, stack_base)?;
        write_u64(&mut self.memory, self.teb + 0x10, stack_limit)?;
        write_u64(&mut self.memory, self.teb + 0x30, self.teb)?;
        write_u64(&mut self.memory, self.teb + 0x40, u64::from(pid))?;
        write_u64(&mut self.memory, self.teb + 0x48, u64::from(tid))?;
        write_u64(&mut self.memory, self.teb + 0x58, self.teb + 0x1480)?;
        write_u64(&mut self.memory, self.teb + 0x60, self.peb)?;
        write_u64(&mut self.memory, self.teb + 0x298, self.teb + 0x298)?;
        write_u64(&mut self.memory, self.teb + 0x2a0, self.teb + 0x298)?;
        write_u64(&mut self.memory, self.teb + 0x2c8, self.teb + 0x290)?;
        // file_name_AtoW converts into the TEB static Unicode buffer.
        self.memory
            .write(self.teb + 0x125a, &(261u16 * 2).to_le_bytes())
            .map_err(map_error)?;
        write_u64(&mut self.memory, self.teb + 0x1260, self.teb + 0x1268)?;
        write_u64(&mut self.memory, self.teb + 0x1478, stack_limit)?;
        write_u64(&mut self.memory, self.peb + 0x10, exe_base)?;
        write_u32(&mut self.memory, self.peb + 0xb8, 1)?;
        write_u32(&mut self.memory, self.peb + 0x118, 10)?;
        write_u32(&mut self.memory, self.peb + 0x11c, 0)?;
        write_u32(&mut self.memory, self.peb + 0x120, 19045)?;
        write_u32(&mut self.memory, self.peb + 0x124, 2)?;
        write_u64(&mut self.memory, self.peb + 0x20, params)?;
        let path = launch.image_path.as_str();
        self.nt.image_path = format!(r"\??\{path}");
        let mut dir = launch.current_dir.clone();
        if !dir.ends_with('\\') {
            dir.push('\\');
        }
        // UNICODE_STRING headers sit inside RTL_USER_PROCESS_PARAMETERS.
        // Keep each Buffer after the 1040-byte structure so ImagePathName
        // cannot overwrite CommandLine.
        let cmd_units = launch.command_line.encode_utf16().count() + 1;
        if cmd_units > WINE64_COMMAND_LINE_WCHAR_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Wine64 command line exceeds {WINE64_COMMAND_LINE_WCHAR_LIMIT} UTF-16 units"
                ),
            ));
        }
        let mut data = params + 0x410;
        write_u32(&mut self.memory, params + 4, 0x410)?;
        write_u32(&mut self.memory, params + 8, 1)?;
        // RtlSetCurrentDirectory_U appends a trailing slash into DosPath.
        let cmd_max = (cmd_units * 2).clamp(260 * 2, WINE64_COMMAND_LINE_WCHAR_LIMIT * 2) as u16;
        let dir_max = ((dir.encode_utf16().count() + 1) * 2).clamp(260 * 2, 4096) as u16;
        let path_max = ((path.encode_utf16().count() + 1) * 2).clamp(260 * 2, 4096) as u16;
        data = write_unicode_at(&mut self.memory, params + 0x38, data, &dir, dir_max)?;
        data = write_unicode_at(&mut self.memory, params + 0x60, data, path, path_max)?;
        // Bound the command-line write so it cannot grow past the PEB params block
        // into later UNICODE_STRING slots when a caller bypasses the CLI check.
        if data
            .checked_add(u64::from(cmd_max))
            .is_none_or(|end| end > params + 0x2000)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Wine64 command line does not fit in the process-parameter block",
            ));
        }
        data = write_unicode_at(
            &mut self.memory,
            params + 0x70,
            data,
            &launch.command_line,
            cmd_max,
        )?;
        data = write_unicode_at(&mut self.memory, params + 0xb0, data, path, path_max)?;
        let env: Vec<u8> = match launch.environment.clone() {
            Some(block) => block,
            None => build_environment_block(&[])?,
        };
        let env_base = if data + env.len() as u64 <= params + 0x2000 {
            self.memory.write(data, &env).map_err(map_error)?;
            write_u32(
                &mut self.memory,
                params,
                (data + env.len() as u64 - params) as u32,
            )?;
            data
        } else {
            let env_pages = (env.len() as u64).div_ceil(PAGE).max(1) * PAGE;
            let base = self.nt.next_alloc;
            self.nt.next_alloc = base.saturating_add(env_pages);
            self.memory
                .map_zeroed(
                    base,
                    env_pages,
                    Permissions {
                        read: true,
                        write: true,
                        execute: false,
                    },
                )
                .map_err(map_error)?;
            self.memory.write(base, &env).map_err(map_error)?;
            write_u32(&mut self.memory, params, (data - params) as u32)?;
            base
        };
        write_u64(&mut self.memory, params + 0x80, env_base)?;
        write_u64(&mut self.memory, params + 0x3f0, env.len() as u64)?;
        self.nt.peb = self.peb;
        self.nt.teb = self.teb;
        // Wine's gdi32 indexes PEB.GdiSharedHandleTable (PEB + 0xf8) by the low 16 bits
        // of GDI handles (24 bytes per entry). Allocate a zeroed table so lookups never
        // dereference NULL.
        let gdi_table_size = 65536u64 * 24;
        let gdi_table_base = self.nt.next_alloc;
        self.nt.next_alloc = gdi_table_base.saturating_add(gdi_table_size);
        self.memory
            .map_zeroed(
                gdi_table_base,
                gdi_table_size,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .map_err(map_error)?;
        write_u64(&mut self.memory, self.peb + 0xf8, gdi_table_base)?;
        Ok(())
    }

    fn install_api_set_map(&mut self, bytes: &[u8]) -> io::Result<u64> {
        let Some(map) = extract_apiset_section(bytes) else {
            return Err(unsupported(
                "apisetschema.dll holds no valid v6 API set map",
            ));
        };
        let size = (map.len() as u64).div_ceil(PAGE).max(1) * PAGE;
        let base = self.nt.next_alloc;
        self.nt.next_alloc = base.saturating_add(size);
        self.memory
            .map_zeroed(
                base,
                size,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .map_err(map_error)?;
        self.memory.write(base, map).map_err(map_error)?;
        self.memory
            .protect(
                base,
                size,
                Permissions {
                    read: true,
                    write: false,
                    execute: false,
                },
            )
            .map_err(map_error)?;
        // PEB.ApiSetMap sits at offset 0x68 on Win64.
        write_u64(&mut self.memory, self.peb + 0x68, base)?;
        Ok(base)
    }

    fn install_fronts(&mut self) -> io::Result<()> {
        let arena = 0x0000_0002_0000_0000;
        let mut fronts = match Fronts::new(
            &mut self.memory,
            arena,
            256 * 1024 * 1024,
            self.front_thunks.clone(),
        ) {
            Ok(fronts) => fronts,
            Err(_) => Fronts::new(
                &mut self.memory,
                arena,
                16 * 1024 * 1024,
                self.front_thunks.clone(),
            )
            .map_err(io::Error::other)?,
        };
        if let Some(host) = &self.host
            && let Some(tx) = &host.audio
            && fronts.attach_audio(tx)
        {
            (host.wake)();
        }
        self.fronts = Some(fronts);
        Ok(())
    }

    fn load_unix_libraries(&mut self) -> io::Result<()> {
        let mut names: Vec<String> = fs::read_dir(&self.unix)?
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                name.ends_with(".so").then_some(name)
            })
            .collect();
        names.sort();
        for name in names {
            self.load_unix(&name)?;
        }
        Ok(())
    }

    fn load_unix(&mut self, name: &str) -> io::Result<u64> {
        let path = self.unix.join(name);
        let bytes = fs::read(&path)?;
        let image =
            elf64_image::load(&bytes).map_err(|error| io::Error::other(error.to_string()))?;
        let base = self.elf_next;
        self.elf_next += image.span.div_ceil(PAGE) * PAGE + PAGE;
        map_elf(&mut self.memory, &image, base)?;
        self.reloc_elf(&image, base)?;
        if let Some(&funcs) = image.exports().get("__wine_unix_call_funcs") {
            self.nt.note_unix(name, base + funcs);
        }
        Ok(base)
    }

    fn reloc_elf(&mut self, image: &ElfImage, base: u64) -> io::Result<()> {
        for rela in &image.relocations {
            let place = base + rela.offset;
            let symbol = image.symbols.get(rela.symbol as usize);
            let value = match rela.kind {
                R_X86_64_RELATIVE => (base as i64 + rela.addend) as u64,
                R_X86_64_64 | R_X86_64_GLOB_DAT | R_X86_64_JUMP_SLOT => {
                    let resolved = match symbol {
                        Some(symbol) if symbol.defined => base + symbol.value,
                        Some(symbol) => self.host_symbol(&symbol.name)?,
                        None => 0,
                    };
                    if rela.kind == R_X86_64_64 {
                        (resolved as i64 + rela.addend) as u64
                    } else {
                        resolved
                    }
                }
                _ => continue,
            };
            self.memory
                .write(place, &value.to_le_bytes())
                .map_err(map_error)?;
        }
        Ok(())
    }

    fn host_symbol(&mut self, name: &str) -> io::Result<u64> {
        if (name.starts_with("Nt") || name.starts_with("__wine"))
            && let Some(ntdll) = self.modules.get("ntdll.dll")
            && let Some(&address) = ntdll.exports.get(name)
        {
            return Ok(address);
        }
        let thunk = self.thunks.alloc(Thunk::ReturnZero)?;
        self.host_sysv.insert(thunk, name.to_string());
        let _ = self.host_sysv.get(&thunk);
        Ok(thunk)
    }

    fn start_thread(
        &mut self,
        ldr: u64,
        rtl: u64,
        entry: u64,
        client: Option<Client>,
    ) -> io::Result<u32> {
        let stack_base = STACK_TOP;
        let stack_limit = stack_base - 0x20_0000;
        let context = stack_base - 0x600;
        // Wine starts RtlUserThreadStart at StackBase-0x28, so RSP is 8 mod 16.
        let rsp = stack_base - 0x28;
        write_u64(&mut self.memory, context + 0x30, 0x0010_0007)?;
        self.memory
            .write(context + 0x38, &0x33u16.to_le_bytes())
            .map_err(map_error)?;
        self.memory
            .write(context + 0x3a, &0x2bu16.to_le_bytes())
            .map_err(map_error)?;
        self.memory
            .write(context + 0x3c, &0x2bu16.to_le_bytes())
            .map_err(map_error)?;
        self.memory
            .write(context + 0x3e, &0x53u16.to_le_bytes())
            .map_err(map_error)?;
        self.memory
            .write(context + 0x40, &0x2bu16.to_le_bytes())
            .map_err(map_error)?;
        self.memory
            .write(context + 0x42, &0x2bu16.to_le_bytes())
            .map_err(map_error)?;
        write_u64(&mut self.memory, context + 0x80, entry)?;
        write_u64(&mut self.memory, context + 0x88, self.peb)?;
        write_u64(&mut self.memory, context + 0x98, rsp)?;
        write_u64(&mut self.memory, context + 0xf8, rtl)?;
        let mut state = ScalarState::new(ldr);
        state.regs[RSP] = ((context - 0x80) & !0xf) - 0x28;
        state.regs[RCX] = context;
        state.regs[RDX] = 0;
        state.regs[R8] = 0;
        state.regs[R9] = 0;
        state.gs_base = self.teb;
        write_u64(&mut self.memory, state.regs[RSP], 0)?;
        let pid = client.as_ref().map_or(1, |c| c.pid);
        let mut threads = threads::ThreadTable::new(
            state,
            self.teb,
            stack_base,
            stack_limit,
            entry,
            client,
            pid,
            self.peb,
            self.teb
                .min(STACK_TOP - 0x40_0000)
                .saturating_sub(0x10_0000),
            ldr,
            rtl,
        );
        self.run_threads(&mut threads)
    }

    #[cfg(test)]
    pub(super) fn for_unit_test(
        memory: GuestAddressSpace,
        nt: Nt,
        thunk_base: u64,
        peb: u64,
        teb: u64,
    ) -> Self {
        Self {
            memory,
            thunks: Thunks::new(thunk_base),
            modules: HashMap::new(),
            windows: PathBuf::new(),
            unix: PathBuf::new(),
            nt,
            media: super::wine_media::WineMedia::new(),
            audio: super::wine_audio::WineAudio::new(),
            fronts: None,
            front_thunks: HashMap::new(),
            co_create_trampoline: None,
            mf_session_trampoline: None,
            crt_stub_cursor: None,
            mf_session_get_service_vtbl: None,
            mf_session_get_service_orig: None,
            active_video_renderer: None,
            mf_scratch: None,
            syscall_thunk: 0,
            unix_thunk: 0,
            callback_return_thunk: 0,
            peb,
            teb,
            limit: Some(Duration::from_secs(10)),
            frame_limit: None,
            // Unit fixtures leave skip off; enable explicitly in clock tests.
            time_skip: false,
            stop_reason: None,
            family_has_child: false,
            retired: 0,
            front_scan_count: usize::MAX,
            elf_next: 0x0000_7f00_0000_0000,
            host_sysv: HashMap::new(),
            seh: super::seh::FunctionTableRegistry::default(),
            exe_name: "test.exe".to_string(),
            codepage: 932,
            host: None,
            last_sent_present: 0,
            last_dialog_set: adv_device::ui::DialogSet::default(),
            last_dialog_refresh: None,
            pending_dialog_events: std::collections::VecDeque::new(),
            dialog_dirty: false,
            in_dialog_refresh: false,
            host_closed: false,
            profile: None,
            #[cfg(all(
                target_arch = "aarch64",
                any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "macos",
                    target_os = "ios"
                )
            ))]
            jit: None,
        }
    }

    #[cfg(test)]
    pub(super) fn run_unit_test(&mut self, entry: u64, stack_base: u64) -> io::Result<u32> {
        let mut state = ScalarState::new(entry);
        state.regs[RSP] = stack_base - 0x28;
        state.gs_base = self.teb;
        write_u64(&mut self.memory, state.regs[RSP], 0)?;
        let mut threads = threads::ThreadTable::new(
            state,
            self.teb,
            stack_base,
            stack_base - 0x2_0000,
            entry,
            None,
            1,
            self.peb,
            self.teb.saturating_sub(0x10_0000),
            0,
            0,
        );
        self.run_threads(&mut threads)
    }

    fn register_module_pdata(&mut self, base: u64, image: &Pe64Image<'_>) {
        if image.headers().dirs[3].rva != 0
            && let Ok(functions) = image.runtime_functions()
            && !functions.is_empty()
        {
            self.seh.add_static(super::seh::StaticModulePdata {
                image_base: base,
                image_size: u64::from(image.mapped_size()),
                pdata_va: base + u64::from(image.headers().dirs[3].rva),
                functions,
            });
        }
    }

    fn drain_pending_pdata(&mut self) {
        for (image_base, image_size, pdata_va, functions) in self.nt.take_pending_pdata() {
            self.seh.add_static(super::seh::StaticModulePdata {
                image_base,
                image_size,
                pdata_va,
                functions,
            });
        }
    }

    fn run_threads(&mut self, threads: &mut threads::ThreadTable) -> io::Result<u32> {
        // Bootstrap images precede the first guest syscall.
        self.patch_loaded_fronts()?;
        let result = self.run_threads_until(threads, None);
        if let Some(prof) = self.profile.as_ref() {
            let presented = self.fronts.as_ref().map_or(0, Fronts::presented);
            prof.report_total(self.retired, presented);
            #[cfg(all(
                target_arch = "aarch64",
                any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "macos",
                    target_os = "ios"
                )
            ))]
            if let Some(jit) = self.jit.as_ref()
                && let Some(line) = jit.format_profile_summary()
            {
                eprintln!("{line}");
            }
            eprintln!("{}", super::wine_fronts::d3d_draw_profile_summary());
        }
        match result? {
            RunStop::Exited(code) => Ok(code),
            RunStop::HitStop(_) => Ok(threads.current().exit_code.unwrap_or(0)),
        }
    }

    fn ctrl_time_skip_requested(&self) -> bool {
        if !self.time_skip || self.family_has_child {
            return false;
        }
        // Startup skip needs a presenter so "before the first frame" is defined.
        // Without fronts, only Ctrl (also tracked on fronts) can request a skip.
        let Some(fronts) = self.fronts.as_ref() else {
            return false;
        };
        let startup = fronts.presented() == 0;
        let ctrl = {
            let keys = fronts.keyboard_state();
            [0x11usize, 0xa2, 0xa3]
                .into_iter()
                .any(|vk| keys[vk] & 0x80 != 0)
        };
        startup || ctrl
    }

    /// Advance the published guest clock and wake waits at `deadline` (PROC-CLOCK-1).
    fn apply_time_skip(&mut self, threads: &mut threads::ThreadTable, deadline: Instant) -> bool {
        if threads
            .slots
            .iter()
            .any(|slot| matches!(slot.status, threads::ThreadStatus::WaitingModern { .. }))
        {
            return false;
        }
        let now = Instant::now();
        if deadline <= now {
            return false;
        }
        let skip = deadline.saturating_duration_since(now);
        if skip.is_zero() {
            return false;
        }
        self.nt.started = self.nt.started.checked_sub(skip).unwrap_or(self.nt.started);
        threads.wake_expired(deadline);
        true
    }

    fn run_threads_until(
        &mut self,
        threads: &mut threads::ThreadTable,
        stop: Option<(usize, u64)>,
    ) -> io::Result<RunStop> {
        let mut shared_clock = clock::SharedClock::default();
        loop {
            if self.nt.has_child_handles() {
                self.family_has_child = true;
            }
            let elapsed = self.nt.started.elapsed();
            if let Some(limit) = self.limit
                && elapsed >= limit
            {
                let presented = self.fronts.as_ref().map_or(0, Fronts::presented);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "AMD64 Wine guest reached the time limit (retired={}, presented={}); missing {:?}",
                        self.retired, presented, self.nt.missing
                    ),
                ));
            }
            let presented = self.fronts.as_ref().map_or(0, Fronts::presented);
            if let Some(frames) = self.frame_limit
                && presented >= frames
            {
                self.stop_reason = Some("frame_limit");
                return Ok(RunStop::Exited(threads.current().exit_code.unwrap_or(0)));
            }
            self.pump_host_bridge();
            if stop.is_none() && !self.in_dialog_refresh {
                self.pump_dialog_bridge(threads)?;
            }
            if let Some(fronts) = &mut self.fronts {
                fronts.sync_audio(&mut self.memory, elapsed);
                let now_us = elapsed.as_micros() as u64;
                for event in self.audio.pump_periods(&mut fronts.audio_out, now_us) {
                    fronts.pending_event_signals.push(event);
                }
                fronts.pump_media(&mut self.memory, &mut self.nt, elapsed);
            }
            let signals = self
                .fronts
                .as_mut()
                .map_or_else(Vec::new, Fronts::take_pending_event_signals);
            for handle in signals {
                if self.nt.signal_event(handle, None) {
                    continue;
                }
                for slot in &mut threads.slots {
                    if let Some(client) = slot.client.as_mut()
                        && self.nt.signal_event(handle, Some(client))
                    {
                        break;
                    }
                }
            }
            if stop.is_none()
                && let Some(prof) = self.profile.as_mut()
            {
                let presented = self.fronts.as_ref().map_or(0, Fronts::presented);
                prof.maybe_report(self.retired, presented);
            }
            if self.host_closed {
                return Ok(RunStop::Exited(0));
            }
            shared_clock.refresh(&mut self.memory, elapsed)?;
            let now = Instant::now();
            threads.wake_expired(now);
            self.poll_waiting_threads(threads)?;

            let prev_idx = threads.current;
            let next = if threads.current().is_runnable() {
                Some(threads.current)
            } else {
                threads.pick_next_runnable()
            };
            if let Some(active_idx) = next
                && active_idx != prev_idx
            {
                threads.reclaim_slot(&mut self.memory, prev_idx);
            }
            let Some(active_idx) = next else {
                if threads.live_count() == 0 {
                    return Ok(RunStop::Exited(threads.current().exit_code.unwrap_or(0)));
                }
                let remaining_limit = self
                    .limit
                    .map_or(Duration::from_millis(1), |l| l.saturating_sub(elapsed));
                let nearest = [
                    threads.nearest_deadline(),
                    self.fronts
                        .as_ref()
                        .and_then(Fronts::nearest_timer_deadline),
                ]
                .into_iter()
                .flatten()
                .min();
                if let Some(deadline) = nearest
                    && self.ctrl_time_skip_requested()
                    && self.apply_time_skip(threads, deadline)
                {
                    continue;
                }
                let sleep_for = nearest
                    .map_or(Duration::from_millis(1), |d| {
                        d.saturating_duration_since(now)
                            .min(Duration::from_millis(1))
                    })
                    .min(remaining_limit);
                if !sleep_for.is_zero() {
                    let t0 = self.profile.as_ref().map(|_| Instant::now());
                    if self.media.has_active() {
                        self.media.wait(sleep_for);
                    } else {
                        std::thread::sleep(sleep_for);
                    }
                    if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                        prof.record_sleep(t0.elapsed());
                    }
                }
                continue;
            };
            threads.current = active_idx;
            let (quantum_limit, jit_budget) = if self.jit.is_some() {
                if threads.runnable_count() <= 1 {
                    // Allow a full 1 MiB pixel strip when no other thread is runnable.
                    (2_000_000u64, 2_000_000u64)
                } else {
                    (262_144u64, 262_144u64)
                }
            } else {
                (threads::QUANTUM_INSTRUCTIONS, 0u64)
            };
            let mut quantum = 0u64;
            let mut yield_turn = false;
            while quantum < quantum_limit && !yield_turn {
                let elapsed = self.nt.started.elapsed();
                if let Some(limit) = self.limit
                    && elapsed >= limit
                {
                    let presented = self.fronts.as_ref().map_or(0, Fronts::presented);
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "AMD64 Wine guest reached the time limit (retired={}, presented={}); missing {:?}",
                            self.retired, presented, self.nt.missing
                        ),
                    ));
                }
                let presented = self.fronts.as_ref().map_or(0, Fronts::presented);
                if let Some(frames) = self.frame_limit
                    && presented >= frames
                {
                    self.stop_reason = Some("frame_limit");
                    return Ok(RunStop::Exited(threads.current().exit_code.unwrap_or(0)));
                }
                shared_clock.refresh(&mut self.memory, elapsed)?;
                if !threads.current().is_runnable() {
                    break;
                }
                let rip = threads.current().state.rip;
                if stop == Some((threads.current, rip)) {
                    return Ok(RunStop::HitStop(threads.current().state.regs[0]));
                }
                if let Some(thunk) = self.thunks.lookup(rip) {
                    match self.dispatch(thunk, threads).map_err(|error| {
                        io::Error::other(format!(
                            "{error} at {:#x}; retired {}; missing {:?}",
                            rip, self.retired, self.nt.missing
                        ))
                    })? {
                        DispatchStep::Continue => {}
                        DispatchStep::Yield => yield_turn = true,
                        DispatchStep::Exit(code) => return Ok(RunStop::Exited(code)),
                    }
                    quantum += 1;
                    continue;
                }
                if is_syscall(&self.memory, rip) {
                    // Wine x64 stubs use the SYSCALL instruction. The dispatcher
                    // returns like the stub: NtContinue keeps the restored RIP,
                    // other calls pop or advance past the instruction.
                    match self.dispatch_syscall(threads).map_err(|error| {
                        let cur = threads.current();
                        io::Error::other(format!(
                            "{error} at {:#x}; rsp={:#x}; retired {}; missing {:?}",
                            rip, cur.state.regs[RSP], self.retired, self.nt.missing
                        ))
                    })? {
                        DispatchStep::Continue => {}
                        DispatchStep::Yield => yield_turn = true,
                        DispatchStep::Exit(code) => return Ok(RunStop::Exited(code)),
                    }
                    self.retired += 1;
                    quantum += 1;
                    continue;
                }
                let thunk_range = self.thunks.base..self.thunks.base + 0x10_0000;
                if stop.is_none() || stop.is_some_and(|(_, srip)| thunk_range.contains(&srip)) {
                    #[cfg(all(
                        target_arch = "aarch64",
                        any(
                            target_os = "linux",
                            target_os = "android",
                            target_os = "macos",
                            target_os = "ios"
                        )
                    ))]
                    if self.jit.is_some() {
                        let budget = jit_budget;
                        let jit_t0 = self.profile.as_ref().map(|_| Instant::now());
                        let outcome = {
                            let jit = self.jit.as_mut().expect("jit checked");
                            let (stack_limit, stack_base) = {
                                let slot = threads.current();
                                (slot.stack_limit, slot.stack_base)
                            };
                            jit_console::run_slice(
                                jit,
                                &mut self.memory,
                                &mut threads.current_mut().state,
                                budget,
                                u64::MAX,
                                stack_limit,
                                stack_base,
                                Some(thunk_range),
                            )?
                        };
                        if let (Some(t0), Some(prof)) = (jit_t0, self.profile.as_mut()) {
                            let jit = self.jit.as_ref().expect("jit checked");
                            prof.record_jit(t0.elapsed(), jit.stats.jit_compile_time);
                        }
                        use adv_cpu::amd64_jit::Amd64SliceOutcome;
                        let slice_retired = match outcome {
                            Amd64SliceOutcome::BudgetExhausted { retired }
                            | Amd64SliceOutcome::BudgetPartial { retired, .. }
                            | Amd64SliceOutcome::ThunkEntry { retired }
                            | Amd64SliceOutcome::RootReturn { retired }
                            | Amd64SliceOutcome::StackGrowth { retired, .. }
                            | Amd64SliceOutcome::Fallback { retired, .. }
                            | Amd64SliceOutcome::Fault { retired, .. } => retired,
                        };
                        self.retired += slice_retired;
                        quantum += slice_retired;
                        match outcome {
                            Amd64SliceOutcome::BudgetExhausted { .. } => {}
                            Amd64SliceOutcome::BudgetPartial { remaining, .. } => {
                                // The next block did not fit the slice budget.
                                // Finish the remaining instructions with the
                                // interpreter so the guest makes progress
                                // instead of re-entering the same partial block.
                                for _ in 0..remaining {
                                    if quantum >= quantum_limit {
                                        break;
                                    }
                                    let cur_rip = threads.current().state.rip;
                                    if stop == Some((threads.current, cur_rip)) {
                                        return Ok(RunStop::HitStop(
                                            threads.current().state.regs[0],
                                        ));
                                    }
                                    if is_syscall(&self.memory, cur_rip) {
                                        match self.dispatch_syscall(threads).map_err(|error| {
                                            let cur = threads.current();
                                            io::Error::other(format!(
                                                "{error} at {:#x}; rsp={:#x}; retired {}; missing {:?}",
                                                cur_rip,
                                                cur.state.regs[RSP],
                                                self.retired,
                                                self.nt.missing
                                            ))
                                        })? {
                                            DispatchStep::Continue => {}
                                            DispatchStep::Yield => yield_turn = true,
                                            DispatchStep::Exit(code) => {
                                                return Ok(RunStop::Exited(code));
                                            }
                                        }
                                        self.retired += 1;
                                        quantum += 1;
                                        if yield_turn {
                                            break;
                                        }
                                        continue;
                                    }
                                    let t0 = self.profile.as_ref().map(|_| Instant::now());
                                    let step = threads.current_mut().state.step(&mut self.memory);
                                    if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                                        prof.record_interp(t0.elapsed());
                                    }
                                    match step {
                                        Ok(ScalarStep::Returned | ScalarStep::Advanced) => {
                                            self.retired += 1;
                                            quantum += 1;
                                        }
                                        Err(error) => {
                                            if matches!(
                                                error,
                                                ScalarStepError::Read(_)
                                                    | ScalarStepError::Write(_)
                                                    | ScalarStepError::Fetch(_)
                                            ) && let Some(addr) = fault_address(error)
                                                && self
                                                    .nt
                                                    .ensure_reserved_page(&mut self.memory, addr)
                                            {
                                                let step2 = threads
                                                    .current_mut()
                                                    .state
                                                    .step(&mut self.memory);
                                                match step2 {
                                                    Ok(
                                                        ScalarStep::Returned | ScalarStep::Advanced,
                                                    ) => {
                                                        self.retired += 1;
                                                        quantum += 1;
                                                    }
                                                    Err(error2) => {
                                                        if let Some((code, params)) =
                                                            scalar_error_to_exception(error2)
                                                            && self.dispatch_exception(
                                                                threads, code, 0, cur_rip, &params,
                                                            )?
                                                        {
                                                            self.retired += 1;
                                                            quantum += 1;
                                                        } else {
                                                            let cur = threads.current();
                                                            return Err(io::Error::other(format!(
                                                                "AMD64 Wine guest stopped: {error2:?} at {:#x}; retired {}; missing {:?}",
                                                                cur.state.rip,
                                                                self.retired,
                                                                self.nt.missing
                                                            )));
                                                        }
                                                    }
                                                }
                                            } else if let Some((code, params)) =
                                                scalar_error_to_exception(error)
                                                && self.dispatch_exception(
                                                    threads, code, 0, cur_rip, &params,
                                                )?
                                            {
                                                self.retired += 1;
                                                quantum += 1;
                                            } else {
                                                let cur = threads.current();
                                                return Err(io::Error::other(format!(
                                                    "AMD64 Wine guest stopped: {error:?} at {:#x}; retired {}; missing {:?}",
                                                    cur.state.rip, self.retired, self.nt.missing
                                                )));
                                            }
                                        }
                                    }
                                    if yield_turn {
                                        break;
                                    }
                                }
                            }
                            Amd64SliceOutcome::ThunkEntry { .. } => {
                                let thunk_rip = threads.current().state.rip;
                                if stop == Some((threads.current, thunk_rip)) {
                                    return Ok(RunStop::HitStop(threads.current().state.regs[0]));
                                }
                                if let Some(thunk) = self.thunks.lookup(thunk_rip) {
                                    match self.dispatch(thunk, threads).map_err(|error| {
                                        io::Error::other(format!(
                                            "{error} at {:#x}; retired {}; missing {:?}",
                                            thunk_rip, self.retired, self.nt.missing
                                        ))
                                    })? {
                                        DispatchStep::Continue => {}
                                        DispatchStep::Yield => yield_turn = true,
                                        DispatchStep::Exit(code) => {
                                            return Ok(RunStop::Exited(code));
                                        }
                                    }
                                    quantum += 1;
                                } else if slice_retired == 0 {
                                    // The engine stopped at the thunk-range
                                    // entry without retiring; step the entry
                                    // once so the guest keeps making progress.
                                    let t0 = self.profile.as_ref().map(|_| Instant::now());
                                    let step = threads.current_mut().state.step(&mut self.memory);
                                    if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                                        prof.record_interp(t0.elapsed());
                                    }
                                    match step {
                                        Ok(ScalarStep::Returned | ScalarStep::Advanced) => {
                                            self.retired += 1;
                                            quantum += 1;
                                        }
                                        Err(error) => {
                                            if matches!(
                                                error,
                                                ScalarStepError::Read(_)
                                                    | ScalarStepError::Write(_)
                                                    | ScalarStepError::Fetch(_)
                                            ) && let Some(addr) = fault_address(error)
                                                && self
                                                    .nt
                                                    .ensure_reserved_page(&mut self.memory, addr)
                                            {
                                                let step2 = threads
                                                    .current_mut()
                                                    .state
                                                    .step(&mut self.memory);
                                                match step2 {
                                                    Ok(
                                                        ScalarStep::Returned | ScalarStep::Advanced,
                                                    ) => {
                                                        self.retired += 1;
                                                        quantum += 1;
                                                    }
                                                    Err(error2) => {
                                                        if let Some((code, params)) =
                                                            scalar_error_to_exception(error2)
                                                            && self.dispatch_exception(
                                                                threads, code, 0, thunk_rip,
                                                                &params,
                                                            )?
                                                        {
                                                            self.retired += 1;
                                                            quantum += 1;
                                                        } else {
                                                            let cur = threads.current();
                                                            return Err(io::Error::other(format!(
                                                                "AMD64 Wine guest stopped: {error2:?} at {:#x}; retired {}; missing {:?}",
                                                                cur.state.rip,
                                                                self.retired,
                                                                self.nt.missing
                                                            )));
                                                        }
                                                    }
                                                }
                                            } else if let Some((code, params)) =
                                                scalar_error_to_exception(error)
                                                && self.dispatch_exception(
                                                    threads, code, 0, thunk_rip, &params,
                                                )?
                                            {
                                                self.retired += 1;
                                                quantum += 1;
                                            } else {
                                                let cur = threads.current();
                                                return Err(io::Error::other(format!(
                                                    "AMD64 Wine guest stopped: {error:?} at {:#x}; retired {}; missing {:?}",
                                                    cur.state.rip, self.retired, self.nt.missing
                                                )));
                                            }
                                        }
                                    }
                                }
                            }
                            Amd64SliceOutcome::RootReturn { .. }
                            | Amd64SliceOutcome::Fallback { .. } => {
                                let cur_rip = threads.current().state.rip;
                                if stop == Some((threads.current, cur_rip)) {
                                    return Ok(RunStop::HitStop(threads.current().state.regs[0]));
                                }
                                let is_sys = is_syscall(&self.memory, cur_rip);
                                if is_sys {
                                    match self.dispatch_syscall(threads).map_err(|error| {
                                        let cur = threads.current();
                                        io::Error::other(format!(
                                            "{error} at {:#x}; rsp={:#x}; retired {}; missing {:?}",
                                            cur_rip,
                                            cur.state.regs[RSP],
                                            self.retired,
                                            self.nt.missing
                                        ))
                                    })? {
                                        DispatchStep::Continue => {}
                                        DispatchStep::Yield => yield_turn = true,
                                        DispatchStep::Exit(code) => {
                                            return Ok(RunStop::Exited(code));
                                        }
                                    }
                                    self.retired += 1;
                                    quantum += 1;
                                } else {
                                    let t0 = self.profile.as_ref().map(|_| Instant::now());
                                    let step = threads.current_mut().state.step(&mut self.memory);
                                    if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                                        prof.record_interp(t0.elapsed());
                                    }
                                    match step {
                                        Ok(ScalarStep::Returned | ScalarStep::Advanced) => {
                                            self.retired += 1;
                                            quantum += 1;
                                        }
                                        Err(error) => {
                                            if matches!(
                                                error,
                                                ScalarStepError::Read(_)
                                                    | ScalarStepError::Write(_)
                                                    | ScalarStepError::Fetch(_)
                                            ) && let Some(addr) = fault_address(error)
                                                && self
                                                    .nt
                                                    .ensure_reserved_page(&mut self.memory, addr)
                                            {
                                                let step2 = threads
                                                    .current_mut()
                                                    .state
                                                    .step(&mut self.memory);
                                                match step2 {
                                                    Ok(
                                                        ScalarStep::Returned | ScalarStep::Advanced,
                                                    ) => {
                                                        self.retired += 1;
                                                        quantum += 1;
                                                    }
                                                    Err(error2) => {
                                                        if let Some((code, params)) =
                                                            scalar_error_to_exception(error2)
                                                            && self.dispatch_exception(
                                                                threads, code, 0, cur_rip, &params,
                                                            )?
                                                        {
                                                            self.retired += 1;
                                                            quantum += 1;
                                                        } else {
                                                            let cur = threads.current();
                                                            return Err(io::Error::other(format!(
                                                                "AMD64 Wine guest stopped: {error2:?} at {:#x}; retired {}; missing {:?}",
                                                                cur.state.rip,
                                                                self.retired,
                                                                self.nt.missing
                                                            )));
                                                        }
                                                    }
                                                }
                                            } else if let Some((code, params)) =
                                                scalar_error_to_exception(error)
                                                && self.dispatch_exception(
                                                    threads, code, 0, cur_rip, &params,
                                                )?
                                            {
                                                self.retired += 1;
                                                quantum += 1;
                                            } else {
                                                let cur = threads.current();
                                                return Err(io::Error::other(format!(
                                                    "AMD64 Wine guest stopped: {error:?} at {:#x}; retired {}; missing {:?}",
                                                    cur.state.rip, self.retired, self.nt.missing
                                                )));
                                            }
                                        }
                                    }
                                }
                            }
                            Amd64SliceOutcome::Fault { error, .. } => {
                                let fault_rip = threads.current().state.rip;
                                if matches!(
                                    error,
                                    ScalarStepError::Read(_)
                                        | ScalarStepError::Write(_)
                                        | ScalarStepError::Fetch(_)
                                ) && let Some(addr) = fault_address(error)
                                    && self.nt.ensure_reserved_page(&mut self.memory, addr)
                                {
                                } else if let Some((code, params)) =
                                    scalar_error_to_exception(error)
                                    && self
                                        .dispatch_exception(threads, code, 0, fault_rip, &params)?
                                {
                                } else {
                                    return Err(io::Error::other(format!(
                                        "AMD64 Wine guest stopped: {error:?} at {:#x}; retired {}; missing {:?}",
                                        fault_rip, self.retired, self.nt.missing
                                    )));
                                }
                            }
                            Amd64SliceOutcome::StackGrowth { prev_rsp, .. } => {
                                let cur = threads.current();
                                return Err(io::Error::other(format!(
                                    "AMD64 Wine guest stack growth at rsp={:#x} (prev {:#x}); retired {}; missing {:?}",
                                    cur.state.regs[RSP], prev_rsp, self.retired, self.nt.missing
                                )));
                            }
                        }
                        continue;
                    }
                }
                let t0 = self.profile.as_ref().map(|_| Instant::now());
                let step = threads.current_mut().state.step(&mut self.memory);
                if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                    prof.record_interp(t0.elapsed());
                }
                match step {
                    Ok(ScalarStep::Returned | ScalarStep::Advanced) => {
                        self.retired += 1;
                        quantum += 1;
                    }
                    Err(error) => {
                        if matches!(
                            error,
                            ScalarStepError::Read(_)
                                | ScalarStepError::Write(_)
                                | ScalarStepError::Fetch(_)
                        ) && let Some(addr) = fault_address(error)
                            && self.nt.ensure_reserved_page(&mut self.memory, addr)
                        {
                            continue;
                        }
                        if let Some((code, params)) = scalar_error_to_exception(error)
                            && self.dispatch_exception(threads, code, 0, rip, &params)?
                        {
                            self.retired += 1;
                            quantum += 1;
                            continue;
                        }
                        let cur = threads.current();
                        return Err(io::Error::other(format!(
                            "AMD64 Wine guest stopped: {error:?} at {:#x}; retired {}; missing {:?}",
                            cur.state.rip, self.retired, self.nt.missing
                        )));
                    }
                }
            }
            if threads.pick_next_runnable().is_none() {
                threads.current = active_idx;
            } else if threads.current != active_idx {
                threads.reclaim_slot(&mut self.memory, active_idx);
            }
        }
    }

    fn dispatch_exception(
        &mut self,
        threads: &mut threads::ThreadTable,
        code: u32,
        flags: u32,
        fault_rip: u64,
        params: &[u64],
    ) -> io::Result<bool> {
        let orig_state = threads.current().state.clone();
        // In a Wine64 session with ntdll.dll loaded, hand hardware faults and
        // first-chance exceptions to ntdll!KiUserExceptionDispatcher so guest
        // Vectored Exception Handlers (e.g. Mono's managed fault handler) and
        // dynamic unwind tables run with standard Windows x64 semantics.
        if let Some(dispatcher) = self
            .modules
            .get("ntdll.dll")
            .and_then(|m| m.exports.get("KiUserExceptionDispatcher").copied())
        {
            let frame_rsp = orig_state.regs[RSP].wrapping_sub(0x640) & !0xf;
            let zeros = [0u8; 0x5c0];
            if self.memory.write(frame_rsp, &zeros).is_ok() {
                super::seh::write_context(&mut self.memory, frame_rsp, &orig_state)?;
                super::seh::write_exception_record(
                    &mut self.memory,
                    frame_rsp + 0x4f0,
                    code,
                    flags,
                    fault_rip,
                    params,
                )?;
                // MACHINE_FRAME at RSP + 0x590 matching Wine's KiUserExceptionDispatcher.
                write_u64(&mut self.memory, frame_rsp + 0x590, fault_rip)?;
                write_u64(
                    &mut self.memory,
                    frame_rsp + 0x598,
                    u64::from(orig_state.cs),
                )?;
                write_u64(&mut self.memory, frame_rsp + 0x5a0, orig_state.rflags)?;
                write_u64(&mut self.memory, frame_rsp + 0x5a8, orig_state.regs[RSP])?;
                write_u64(
                    &mut self.memory,
                    frame_rsp + 0x5b0,
                    u64::from(orig_state.ss),
                )?;
                let st = &mut threads.current_mut().state;
                st.regs[RSP] = frame_rsp;
                st.rip = dispatcher;
                st.rflags &= !0x400;
                return Ok(true);
            }
        }
        // Keep all exception marshaling records above the handler stack so
        // invoke_guest_callback cannot overwrite CONTEXT/EXCEPTION_RECORD.
        let frame_base = orig_state.regs[RSP].wrapping_sub(0x1000) & !0xf;
        let ctx_va = frame_base;
        let walk_ctx_va = frame_base + 0x500;
        let exc_rec_va = frame_base + 0xa00;
        let disp_ctx_va = frame_base + 0xb00;

        super::seh::write_exception_record(
            &mut self.memory,
            exc_rec_va,
            code,
            flags,
            fault_rip,
            params,
        )?;
        super::seh::write_context(&mut self.memory, ctx_va, &orig_state)?;
        super::seh::write_context(&mut self.memory, walk_ctx_va, &orig_state)?;

        let mut control_pc = fault_rip;
        for _ in 0..64 {
            if let Some((image_base, func_va, _)) = self.seh.lookup(&self.memory, control_pc)? {
                let res = super::seh::virtual_unwind(
                    &mut self.memory,
                    u32::from(super::seh::UNW_FLAG_EHANDLER),
                    image_base,
                    control_pc,
                    func_va,
                    walk_ctx_va,
                )?;
                if res.handler_va != 0 {
                    super::seh::write_dispatcher_context(
                        &mut self.memory,
                        disp_ctx_va,
                        control_pc,
                        image_base,
                        func_va,
                        res.establisher_frame,
                        ctx_va,
                        res.handler_va,
                        res.handler_data_va,
                    )?;
                    threads.current_mut().state.regs[RSP] = frame_base;
                    let disp = self
                        .invoke_guest_callback(
                            threads,
                            res.handler_va,
                            [exc_rec_va, res.establisher_frame, ctx_va, disp_ctx_va],
                        )
                        .map_err(|error| {
                            let loc = self
                                .nt
                                .module_for_address(fault_rip)
                                .map(|(name, rva)| format!("{name}+{rva:#x}"))
                                .unwrap_or_else(|| format!("{fault_rip:#x}"));
                            io::Error::other(format!("{error} (fault {code:#x} at {loc})"))
                        })?;
                    if disp as u32 == 0 {
                        let mut recovered = orig_state;
                        super::seh::read_context(&self.memory, ctx_va, &mut recovered)?;
                        threads.current_mut().state = recovered;
                        return Ok(true);
                    }
                    if disp as u32 != 1 {
                        break;
                    }
                }
                control_pc = read_u64(&self.memory, walk_ctx_va + 0xf8).unwrap_or(0);
            } else {
                let rsp = read_u64(&self.memory, walk_ctx_va + 0x98).unwrap_or(0);
                let ret = read_u64(&self.memory, rsp).unwrap_or(0);
                if ret == 0 {
                    break;
                }
                write_u64(&mut self.memory, walk_ctx_va + 0xf8, ret)?;
                write_u64(&mut self.memory, walk_ctx_va + 0x98, rsp.wrapping_add(8))?;
                control_pc = ret;
            }
            if control_pc == 0 {
                break;
            }
        }
        threads.current_mut().state = orig_state;
        Ok(false)
    }

    // Direct EVR creation exposes IMFMediaSink, IMFVideoRenderer, IMFGetService
    // and IMFVideoDisplayControl over one shared Wine sample-grabber sink.
    // All four tear-off interface pointers live on the same guest page:
    //   +0   IMFMediaSink           (+8 = root)
    //   +16  IMFVideoRenderer       (+24 = root)
    //   +32  IMFGetService          (+40 = root)
    //   +48  IMFVideoDisplayControl (+56 = root)
    //   +64  refcount (u64)
    //   +72  inner Wine IMFMediaSink (u64, lazily activated)
    //   +80  host SampleSink callback id (u64)
    //   +88  video HWND (u64)
    //   +96  aspect_mode (u32), +100 border_color (u32), +104 prefs (u32), +108 fullscreen (u32)
    //   +112 dest RECT [i32; 4], +128 has_dest (u32)
    //   +136 scratch out-ptr for ActivateObject / IID
    fn ensure_evr_inner_sink(
        &mut self,
        threads: &mut threads::ThreadTable,
        root: u64,
    ) -> io::Result<Result<u64, u64>> {
        const SINK_IID: [u8; 16] = [
            0x60, 0xa6, 0xf2, 0x6e, 0xc0, 0x47, 0x66, 0x46, 0xb1, 0x3d, 0xcb, 0xb7, 0x17, 0xf2,
            0xfa, 0x2c,
        ];
        let ptr = |m: &GuestAddressSpace, at| {
            read_u64(m, at).map_err(|_| io::Error::other("invalid renderer interface"))
        };
        let slot =
            |m: &GuestAddressSpace, obj, index: u64| ptr(m, ptr(m, obj)?.wrapping_add(index * 8));
        let existing = ptr(&self.memory, root + 72)?;
        if existing != 0 {
            return Ok(Ok(existing));
        }
        let stored_hwnd = ptr(&self.memory, root + 88)?;
        let hwnd = if stored_hwnd != 0 {
            stored_hwnd
        } else {
            self.fronts.as_ref().unwrap().active_window()
        };
        let (hr, cb) =
            self.activate_renderer_with_cb(threads, true, [hwnd, root + 136, 0, 0, 0, 0, 0, 0])?;
        if hr != 0 {
            return Ok(Err(hr));
        }
        let act = ptr(&self.memory, root + 136)?;
        self.memory
            .write(root + 144, &SINK_IID)
            .map_err(map_error)?;
        let hr = self.invoke_guest_callback(
            threads,
            slot(&self.memory, act, 33)?,
            [act, root + 144, root + 72, 0],
        )? as u32;
        self.invoke_guest_callback(threads, slot(&self.memory, act, 2)?, [act, 0, 0, 0])?;
        if hr != 0 {
            return Ok(Err(hr.into()));
        }
        write_u64(&mut self.memory, root + 80, cb)?;
        Ok(Ok(ptr(&self.memory, root + 72)?))
    }

    fn video_renderer(
        &mut self,
        threads: &mut threads::ThreadTable,
        method: &str,
        a: [u64; 8],
    ) -> io::Result<u64> {
        use FrontCall::MfVideo;
        const SINK: [u8; 16] = [
            0x60, 0xa6, 0xf2, 0x6e, 0xc0, 0x47, 0x66, 0x46, 0xb1, 0x3d, 0xcb, 0xb7, 0x17, 0xf2,
            0xfa, 0x2c,
        ];
        const RENDERER: [u8; 16] = [
            0x97, 0xd1, 0xdf, 0xdf, 0xca, 0xa9, 0xd8, 0x43, 0xb3, 0x41, 0x6a, 0xf3, 0x50, 0x37,
            0x92, 0xcd,
        ];
        const GET_SERVICE: [u8; 16] = [
            0x88, 0x38, 0x99, 0xfa, 0x83, 0x43, 0x5a, 0x41, 0xa9, 0x30, 0xdd, 0x47, 0x2a, 0x8c,
            0xf6, 0xf7,
        ];
        const RENDER_SERVICE: [u8; 16] = [
            0x6c, 0xa8, 0x92, 0x10, 0x1a, 0xab, 0x9a, 0x45, 0xa3, 0x36, 0x83, 0x1f, 0xbc, 0x4d,
            0x11, 0xff,
        ];
        const DISPLAY_CTRL: [u8; 16] = [
            0xe4, 0xb1, 0x90, 0xa4, 0x84, 0xab, 0x31, 0x4d, 0xa1, 0xb2, 0x18, 0x1e, 0x03, 0xb1,
            0x07, 0x7a,
        ];
        let ptr = |m: &GuestAddressSpace, at| {
            read_u64(m, at).map_err(|_| io::Error::other("invalid renderer interface"))
        };
        let slot =
            |m: &GuestAddressSpace, obj, index: u64| ptr(m, ptr(m, obj)?.wrapping_add(index * 8));

        if method == "Create" {
            let (iid, out) = (a[0], a[1]);
            let mut guid = [0; 16];
            if self.memory.read(iid, &mut guid).is_err() || self.memory.write(out, &[0; 8]).is_err()
            {
                return Ok(0x8000_4003);
            }
            let fronts = self.fronts.as_mut().unwrap();
            let root = fronts
                .create_object(
                    &mut self.memory,
                    0,
                    &[
                        MfVideo("QueryInterface"),
                        MfVideo("AddRef"),
                        MfVideo("Release"),
                        MfVideo("SinkGetCharacteristics"),
                        MfVideo("SinkAddStreamSink"),
                        MfVideo("SinkRemoveStreamSink"),
                        MfVideo("SinkGetStreamSinkCount"),
                        MfVideo("SinkGetStreamSinkByIndex"),
                        MfVideo("SinkGetStreamSinkById"),
                        MfVideo("SinkSetPresentationClock"),
                        MfVideo("SinkGetPresentationClock"),
                        MfVideo("SinkShutdown"),
                    ],
                )
                .map_err(io::Error::other)?;
            let vr_vtbl = fronts
                .create_vtbl(
                    &mut self.memory,
                    &[
                        MfVideo("QueryInterface"),
                        MfVideo("AddRef"),
                        MfVideo("Release"),
                        MfVideo("InitializeRenderer"),
                    ],
                )
                .map_err(io::Error::other)?;
            let gs_vtbl = fronts
                .create_vtbl(
                    &mut self.memory,
                    &[
                        MfVideo("QueryInterface"),
                        MfVideo("AddRef"),
                        MfVideo("Release"),
                        MfVideo("GetService"),
                    ],
                )
                .map_err(io::Error::other)?;
            let dc_vtbl = fronts
                .create_vtbl(
                    &mut self.memory,
                    &[
                        MfVideo("QueryInterface"),
                        MfVideo("AddRef"),
                        MfVideo("Release"),
                        MfVideo("GetNativeVideoSize"),
                        MfVideo("GetIdealVideoSize"),
                        MfVideo("SetVideoPosition"),
                        MfVideo("GetVideoPosition"),
                        MfVideo("SetAspectRatioMode"),
                        MfVideo("GetAspectRatioMode"),
                        MfVideo("SetVideoWindow"),
                        MfVideo("GetVideoWindow"),
                        MfVideo("RepaintVideo"),
                        MfVideo("GetCurrentImage"),
                        MfVideo("SetBorderColor"),
                        MfVideo("GetBorderColor"),
                        MfVideo("SetRenderingPrefs"),
                        MfVideo("GetRenderingPrefs"),
                        MfVideo("SetFullscreen"),
                        MfVideo("GetFullscreen"),
                    ],
                )
                .map_err(io::Error::other)?;
            let hwnd = fronts.active_window();
            write_u64(&mut self.memory, root + 8, root)?;
            write_u64(&mut self.memory, root + 16, vr_vtbl)?;
            write_u64(&mut self.memory, root + 24, root)?;
            write_u64(&mut self.memory, root + 32, gs_vtbl)?;
            write_u64(&mut self.memory, root + 40, root)?;
            write_u64(&mut self.memory, root + 48, dc_vtbl)?;
            write_u64(&mut self.memory, root + 56, root)?;
            write_u64(&mut self.memory, root + 64, 1)?;
            write_u64(&mut self.memory, root + 88, hwnd)?;
            let iface = if guid == SINK || guid == adv_os::com::IUNKNOWN {
                root
            } else if guid == RENDERER {
                root + 16
            } else if guid == GET_SERVICE {
                root + 32
            } else if guid == DISPLAY_CTRL {
                root + 48
            } else {
                return Ok(0x8000_4002);
            };
            self.active_video_renderer = Some(root);
            write_u64(&mut self.memory, out, iface)?;
            return Ok(0);
        }

        let root = ptr(&self.memory, a[0].wrapping_add(8))?;
        match method {
            "InitializeRenderer" | "RepaintVideo" => Ok(0),
            "AddRef" | "Release" => {
                let refs = ptr(&self.memory, root + 64)?;
                let count = if method == "Release" {
                    refs.saturating_sub(1)
                } else {
                    refs.saturating_add(1)
                };
                write_u64(&mut self.memory, root + 64, count)?;
                if count == 0 {
                    if self.active_video_renderer == Some(root) {
                        self.active_video_renderer = None;
                    }
                    let inner = ptr(&self.memory, root + 72)?;
                    if inner != 0 {
                        write_u64(&mut self.memory, root + 72, 0)?;
                        self.invoke_guest_callback(
                            threads,
                            slot(&self.memory, inner, 2)?,
                            [inner, 0, 0, 0],
                        )?;
                    }
                }
                Ok(count)
            }
            "QueryInterface" => {
                let (iid, out) = (a[1], a[2]);
                let mut guid = [0; 16];
                if self.memory.read(iid, &mut guid).is_err()
                    || self.memory.write(out, &[0; 8]).is_err()
                {
                    return Ok(0x8000_4003);
                }
                let iface = if guid == SINK || guid == adv_os::com::IUNKNOWN {
                    Some(root)
                } else if guid == RENDERER {
                    Some(root + 16)
                } else if guid == GET_SERVICE {
                    Some(root + 32)
                } else if guid == DISPLAY_CTRL {
                    Some(root + 48)
                } else {
                    None
                };
                if let Some(iface) = iface {
                    let refs = ptr(&self.memory, root + 64)?;
                    write_u64(&mut self.memory, root + 64, refs.saturating_add(1))?;
                    write_u64(&mut self.memory, out, iface)?;
                    return Ok(0);
                }
                if let Ok(inner) = self.ensure_evr_inner_sink(threads, root)? {
                    let hr = self.invoke_guest_callback(
                        threads,
                        slot(&self.memory, inner, 0)?,
                        [inner, iid, out, 0],
                    )? as u32;
                    return Ok(hr.into());
                }
                Ok(0x8000_4002)
            }
            "GetService" => {
                let (svc_ptr, iid_ptr, out) = (a[1], a[2], a[3]);
                let (mut svc, mut iid) = ([0; 16], [0; 16]);
                if self.memory.read(svc_ptr, &mut svc).is_err()
                    || self.memory.read(iid_ptr, &mut iid).is_err()
                    || self.memory.write(out, &[0; 8]).is_err()
                {
                    return Ok(0x8000_4003);
                }
                let iface = if svc == RENDER_SERVICE
                    && (iid == DISPLAY_CTRL || iid == adv_os::com::IUNKNOWN)
                {
                    Some(root + 48)
                } else if iid == RENDERER {
                    Some(root + 16)
                } else if iid == SINK {
                    Some(root)
                } else {
                    None
                };
                if let Some(iface) = iface {
                    let refs = ptr(&self.memory, root + 64)?;
                    write_u64(&mut self.memory, root + 64, refs.saturating_add(1))?;
                    write_u64(&mut self.memory, out, iface)?;
                    return Ok(0);
                }
                Ok(0xc00d_36ba) // MF_E_UNSUPPORTED_SERVICE
            }
            "SinkGetCharacteristics"
            | "SinkAddStreamSink"
            | "SinkRemoveStreamSink"
            | "SinkGetStreamSinkCount"
            | "SinkGetStreamSinkByIndex"
            | "SinkGetStreamSinkById"
            | "SinkSetPresentationClock"
            | "SinkGetPresentationClock"
            | "SinkShutdown" => {
                let idx = match method {
                    "SinkGetCharacteristics" => 3,
                    "SinkAddStreamSink" => 4,
                    "SinkRemoveStreamSink" => 5,
                    "SinkGetStreamSinkCount" => 6,
                    "SinkGetStreamSinkByIndex" => 7,
                    "SinkGetStreamSinkById" => 8,
                    "SinkSetPresentationClock" => 9,
                    "SinkGetPresentationClock" => 10,
                    _ => 11,
                };
                if method == "SinkShutdown" && ptr(&self.memory, root + 72)? == 0 {
                    return Ok(0);
                }
                let inner = match self.ensure_evr_inner_sink(threads, root)? {
                    Ok(s) => s,
                    Err(hr) => return Ok(hr),
                };
                let hr = self.invoke_guest_callback(
                    threads,
                    slot(&self.memory, inner, idx)?,
                    [inner, a[1], a[2], a[3]],
                )? as u32;
                Ok(hr.into())
            }
            "GetNativeVideoSize" => {
                let cb = ptr(&self.memory, root + 80)?;
                let (w, h) = self
                    .fronts
                    .as_ref()
                    .and_then(|f| f.sample_sink_format(cb))
                    .or_else(|| self.media.renderer_format(true))
                    .unwrap_or((0, 0));
                let mut sz = [0u8; 8];
                sz[..4].copy_from_slice(&(w as i32).to_le_bytes());
                sz[4..8].copy_from_slice(&(h as i32).to_le_bytes());
                if a[1] != 0 && self.memory.write(a[1], &sz).is_err() {
                    return Ok(0x8000_4003);
                }
                if a[2] != 0 && self.memory.write(a[2], &sz).is_err() {
                    return Ok(0x8000_4003);
                }
                Ok(0)
            }
            "GetIdealVideoSize" => {
                let cb = ptr(&self.memory, root + 80)?;
                let (w, h) = self
                    .fronts
                    .as_ref()
                    .and_then(|f| f.sample_sink_format(cb))
                    .or_else(|| self.media.renderer_format(true))
                    .unwrap_or((1, 1));
                if a[1] != 0 {
                    let mut min = [0u8; 8];
                    min[..4].copy_from_slice(&1i32.to_le_bytes());
                    min[4..8].copy_from_slice(&1i32.to_le_bytes());
                    let _ = self.memory.write(a[1], &min);
                }
                if a[2] != 0 {
                    let mut max = [0u8; 8];
                    max[..4].copy_from_slice(&(w as i32).to_le_bytes());
                    max[4..8].copy_from_slice(&(h as i32).to_le_bytes());
                    let _ = self.memory.write(a[2], &max);
                }
                Ok(0)
            }
            "SetVideoPosition" => {
                if a[2] != 0 {
                    let mut rect = [0u8; 16];
                    if self.memory.read(a[2], &mut rect).is_err() {
                        return Ok(0x8000_4003);
                    }
                    let _ = self.memory.write(root + 112, &rect);
                    let _ = self.memory.write(root + 128, &1u32.to_le_bytes());
                    let left = i32::from_le_bytes(rect[0..4].try_into().unwrap());
                    let top = i32::from_le_bytes(rect[4..8].try_into().unwrap());
                    let right = i32::from_le_bytes(rect[8..12].try_into().unwrap());
                    let bottom = i32::from_le_bytes(rect[12..16].try_into().unwrap());
                    let cb = ptr(&self.memory, root + 80)?;
                    if cb != 0 && right > left && bottom > top {
                        self.fronts.as_mut().unwrap().set_sample_sink_destination(
                            cb,
                            Some(adv_device::surface::BlitRect {
                                x: i64::from(left),
                                y: i64::from(top),
                                w: (right - left) as u32,
                                h: (bottom - top) as u32,
                            }),
                        );
                    }
                }
                Ok(0)
            }
            "GetVideoPosition" => {
                if a[1] != 0 {
                    let mut src = [0u8; 16];
                    src[8..12].copy_from_slice(&1.0f32.to_le_bytes());
                    src[12..16].copy_from_slice(&1.0f32.to_le_bytes());
                    let _ = self.memory.write(a[1], &src);
                }
                if a[2] != 0 {
                    let mut rect = [0u8; 16];
                    let _ = self.memory.read(root + 112, &mut rect);
                    let _ = self.memory.write(a[2], &rect);
                }
                Ok(0)
            }
            "SetVideoWindow" => {
                write_u64(&mut self.memory, root + 88, a[1])?;
                let cb = ptr(&self.memory, root + 80)?;
                if cb != 0 {
                    self.fronts
                        .as_mut()
                        .unwrap()
                        .set_sample_sink_window(cb, a[1]);
                }
                Ok(0)
            }
            "GetVideoWindow" => {
                if a[1] == 0 {
                    return Ok(0x8000_4003);
                }
                let hwnd = ptr(&self.memory, root + 88)?;
                write_u64(&mut self.memory, a[1], hwnd)?;
                Ok(0)
            }
            "SetAspectRatioMode" | "SetBorderColor" | "SetRenderingPrefs" | "SetFullscreen" => {
                let off = match method {
                    "SetAspectRatioMode" => 96,
                    "SetBorderColor" => 100,
                    "SetRenderingPrefs" => 104,
                    _ => 108,
                };
                let _ = self.memory.write(root + off, &(a[1] as u32).to_le_bytes());
                Ok(0)
            }
            "GetAspectRatioMode" | "GetBorderColor" | "GetRenderingPrefs" | "GetFullscreen" => {
                if a[1] == 0 {
                    return Ok(0x8000_4003);
                }
                let off = match method {
                    "GetAspectRatioMode" => 96,
                    "GetBorderColor" => 100,
                    "GetRenderingPrefs" => 104,
                    _ => 108,
                };
                let mut val = [0u8; 4];
                let _ = self.memory.read(root + off, &mut val);
                let _ = self.memory.write(a[1], &val);
                Ok(0)
            }
            "GetCurrentImage" => Ok(0x8000_4001),
            _ => Ok(0x8000_4001),
        }
    }

    fn ensure_mf_scratch(&mut self) -> io::Result<u64> {
        if let Some(p) = self.mf_scratch {
            return Ok(p);
        }
        let p = self.nt.next_alloc;
        self.nt.next_alloc = p.saturating_add(PAGE);
        self.memory
            .map_zeroed(
                p,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .map_err(map_error)?;
        self.mf_scratch = Some(p);
        Ok(p)
    }

    fn create_display_control_for_sink(&mut self, cb: u64, hwnd: u64) -> io::Result<u64> {
        use FrontCall::MfVideo;
        let fronts = self.fronts.as_mut().unwrap();
        let root = fronts
            .create_object(
                &mut self.memory,
                0,
                &[
                    MfVideo("QueryInterface"),
                    MfVideo("AddRef"),
                    MfVideo("Release"),
                    MfVideo("SinkGetCharacteristics"),
                    MfVideo("SinkAddStreamSink"),
                    MfVideo("SinkRemoveStreamSink"),
                    MfVideo("SinkGetStreamSinkCount"),
                    MfVideo("SinkGetStreamSinkByIndex"),
                    MfVideo("SinkGetStreamSinkById"),
                    MfVideo("SinkSetPresentationClock"),
                    MfVideo("SinkGetPresentationClock"),
                    MfVideo("SinkShutdown"),
                ],
            )
            .map_err(io::Error::other)?;
        let vr_vtbl = fronts
            .create_vtbl(
                &mut self.memory,
                &[
                    MfVideo("QueryInterface"),
                    MfVideo("AddRef"),
                    MfVideo("Release"),
                    MfVideo("InitializeRenderer"),
                ],
            )
            .map_err(io::Error::other)?;
        let gs_vtbl = fronts
            .create_vtbl(
                &mut self.memory,
                &[
                    MfVideo("QueryInterface"),
                    MfVideo("AddRef"),
                    MfVideo("Release"),
                    MfVideo("GetService"),
                ],
            )
            .map_err(io::Error::other)?;
        let dc_vtbl = fronts
            .create_vtbl(
                &mut self.memory,
                &[
                    MfVideo("QueryInterface"),
                    MfVideo("AddRef"),
                    MfVideo("Release"),
                    MfVideo("GetNativeVideoSize"),
                    MfVideo("GetIdealVideoSize"),
                    MfVideo("SetVideoPosition"),
                    MfVideo("GetVideoPosition"),
                    MfVideo("SetAspectRatioMode"),
                    MfVideo("GetAspectRatioMode"),
                    MfVideo("SetVideoWindow"),
                    MfVideo("GetVideoWindow"),
                    MfVideo("RepaintVideo"),
                    MfVideo("GetCurrentImage"),
                    MfVideo("SetBorderColor"),
                    MfVideo("GetBorderColor"),
                    MfVideo("SetRenderingPrefs"),
                    MfVideo("GetRenderingPrefs"),
                    MfVideo("SetFullscreen"),
                    MfVideo("GetFullscreen"),
                ],
            )
            .map_err(io::Error::other)?;
        write_u64(&mut self.memory, root + 8, root)?;
        write_u64(&mut self.memory, root + 16, vr_vtbl)?;
        write_u64(&mut self.memory, root + 24, root)?;
        write_u64(&mut self.memory, root + 32, gs_vtbl)?;
        write_u64(&mut self.memory, root + 40, root)?;
        write_u64(&mut self.memory, root + 48, dc_vtbl)?;
        write_u64(&mut self.memory, root + 56, root)?;
        write_u64(&mut self.memory, root + 64, 1)?;
        write_u64(&mut self.memory, root + 80, cb)?;
        write_u64(&mut self.memory, root + 88, hwnd)?;
        Ok(root + 48)
    }

    fn try_renderer_service(
        &mut self,
        svc: [u8; 16],
        iid: [u8; 16],
        out: u64,
    ) -> io::Result<Option<u64>> {
        const RENDER_SERVICE: [u8; 16] = [
            0x6c, 0xa8, 0x92, 0x10, 0x1a, 0xab, 0x9a, 0x45, 0xa3, 0x36, 0x83, 0x1f, 0xbc, 0x4d,
            0x11, 0xff,
        ];
        const DISPLAY_CTRL: [u8; 16] = [
            0xe4, 0xb1, 0x90, 0xa4, 0x84, 0xab, 0x31, 0x4d, 0xa1, 0xb2, 0x18, 0x1e, 0x03, 0xb1,
            0x07, 0x7a,
        ];
        const STREAM_VOLUME_SERVICE: [u8; 16] = [
            0x2f, 0xfa, 0xb5, 0xf8, 0xef, 0x32, 0xf5, 0x46, 0xb1, 0x72, 0x13, 0x21, 0x21, 0x2f,
            0xb2, 0xc4,
        ];
        const AUDIO_STREAM_VOL: [u8; 16] = [
            0xdb, 0xbb, 0xb1, 0x76, 0xc8, 0x4e, 0x36, 0x4f, 0xb1, 0x06, 0x70, 0xa9, 0x31, 0x6d,
            0xf5, 0x93,
        ];
        const POLICY_VOLUME_SERVICE: [u8; 16] = [
            0xac, 0xa2, 0xba, 0x1a, 0x3b, 0x9d, 0xc6, 0x47, 0xab, 0x48, 0xc5, 0x95, 0x06, 0xde,
            0x78, 0x4d,
        ];
        const SIMPLE_AUDIO_VOL: [u8; 16] = [
            0x13, 0xdf, 0x9e, 0x08, 0x71, 0xcf, 0x38, 0x43, 0x8d, 0x13, 0x9e, 0x56, 0x9d, 0xbd,
            0xc3, 0x19,
        ];
        if svc == RENDER_SERVICE && (iid == DISPLAY_CTRL || iid == adv_os::com::IUNKNOWN) {
            if let Some(root) = self.active_video_renderer {
                let refs = read_u64(&self.memory, root + 64).unwrap_or(1);
                write_u64(&mut self.memory, root + 64, refs.saturating_add(1))?;
                write_u64(&mut self.memory, out, root + 48)?;
                return Ok(Some(0));
            }
            if let Some((cb, owner, _)) = self
                .fronts
                .as_ref()
                .and_then(|f| f.active_sample_sink(true))
            {
                let dc = self.create_display_control_for_sink(cb, owner)?;
                write_u64(&mut self.memory, out, dc)?;
                return Ok(Some(0));
            }
        }
        if svc == STREAM_VOLUME_SERVICE
            && (iid == AUDIO_STREAM_VOL || iid == adv_os::com::IUNKNOWN)
            && let Some((cb, _, _)) = self
                .fronts
                .as_ref()
                .and_then(|f| f.active_sample_sink(false))
        {
            let vol = self
                .fronts
                .as_mut()
                .unwrap()
                .create_audio_volume(&mut self.memory, cb, false)
                .map_err(io::Error::other)?;
            write_u64(&mut self.memory, out, vol)?;
            return Ok(Some(0));
        }
        if svc == POLICY_VOLUME_SERVICE
            && (iid == SIMPLE_AUDIO_VOL || iid == adv_os::com::IUNKNOWN)
            && let Some((cb, _, _)) = self
                .fronts
                .as_ref()
                .and_then(|f| f.active_sample_sink(false))
        {
            let vol = self
                .fronts
                .as_mut()
                .unwrap()
                .create_audio_volume(&mut self.memory, cb, true)
                .map_err(io::Error::other)?;
            write_u64(&mut self.memory, out, vol)?;
            return Ok(Some(0));
        }
        Ok(None)
    }

    fn mf_create_media_session(
        &mut self,
        threads: &mut threads::ThreadTable,
        a: [u64; 8],
    ) -> io::Result<u64> {
        const GET_SERVICE: [u8; 16] = [
            0x88, 0x38, 0x99, 0xfa, 0x83, 0x43, 0x5a, 0x41, 0xa9, 0x30, 0xdd, 0x47, 0x2a, 0x8c,
            0xf6, 0xf7,
        ];
        let Some(trampoline) = self.mf_session_trampoline else {
            return Ok(0x8000_4001);
        };
        let hr = self.invoke_guest_callback(threads, trampoline, [a[0], a[1], 0, 0])? as u32;
        if hr != 0 || a[1] == 0 {
            return Ok(hr.into());
        }
        let Ok(session) = read_u64(&self.memory, a[1]) else {
            return Ok(0);
        };
        if session == 0 {
            return Ok(0);
        }
        let scratch = self.ensure_mf_scratch()?;
        let ptr = |m: &GuestAddressSpace, at| {
            read_u64(m, at).map_err(|_| io::Error::other("invalid COM interface"))
        };
        let slot =
            |m: &GuestAddressSpace, o, index: u64| ptr(m, ptr(m, o)?.wrapping_add(index * 8));
        self.memory
            .write(scratch + 64, &GET_SERVICE)
            .map_err(map_error)?;
        write_u64(&mut self.memory, scratch + 80, 0)?;
        let qi_hr = self.invoke_guest_callback(
            threads,
            slot(&self.memory, session, 0)?,
            [session, scratch + 64, scratch + 80, 0],
        )? as u32;
        if qi_hr != 0 {
            return Ok(0);
        }
        let gs = ptr(&self.memory, scratch + 80)?;
        if gs == 0 {
            return Ok(0);
        }
        let orig_vtbl = ptr(&self.memory, gs)?;
        let patched_vtbl = if let Some(vtbl) = self.mf_session_get_service_vtbl {
            vtbl
        } else {
            let vtbl = scratch + 256;
            let s0 = ptr(&self.memory, orig_vtbl)?;
            let s1 = ptr(&self.memory, orig_vtbl + 8)?;
            let s2 = ptr(&self.memory, orig_vtbl + 16)?;
            let s3 = ptr(&self.memory, orig_vtbl + 24)?;
            let hook = *self
                .front_thunks
                .get(&FrontCall::MfSessionGetService)
                .ok_or_else(|| unsupported("MfSessionGetService thunk missing"))?;
            write_u64(&mut self.memory, vtbl, s0)?;
            write_u64(&mut self.memory, vtbl + 8, s1)?;
            write_u64(&mut self.memory, vtbl + 16, s2)?;
            write_u64(&mut self.memory, vtbl + 24, hook)?;
            self.mf_session_get_service_orig = Some(s3);
            self.mf_session_get_service_vtbl = Some(vtbl);
            vtbl
        };
        if orig_vtbl != patched_vtbl {
            write_u64(&mut self.memory, gs, patched_vtbl)?;
        }
        let release = ptr(&self.memory, patched_vtbl + 16)?;
        self.invoke_guest_callback(threads, release, [gs, 0, 0, 0])?;
        Ok(0)
    }

    fn mf_session_get_service(
        &mut self,
        threads: &mut threads::ThreadTable,
        a: [u64; 8],
    ) -> io::Result<u64> {
        let Some(orig) = self.mf_session_get_service_orig else {
            return Ok(0x8000_4001);
        };
        let hr = self.invoke_guest_callback(threads, orig, [a[0], a[1], a[2], a[3]])? as u32;
        if hr == 0 {
            return Ok(0);
        }
        let (svc_ptr, iid_ptr, out) = (a[1], a[2], a[3]);
        let (mut svc, mut iid) = ([0; 16], [0; 16]);
        if svc_ptr != 0
            && iid_ptr != 0
            && out != 0
            && self.memory.read(svc_ptr, &mut svc).is_ok()
            && self.memory.read(iid_ptr, &mut iid).is_ok()
            && let Some(handled) = self.try_renderer_service(svc, iid, out)?
        {
            return Ok(handled);
        }
        Ok(hr.into())
    }

    fn mf_get_service(
        &mut self,
        threads: &mut threads::ThreadTable,
        a: [u64; 8],
    ) -> io::Result<u64> {
        const GET_SERVICE: [u8; 16] = [
            0x88, 0x38, 0x99, 0xfa, 0x83, 0x43, 0x5a, 0x41, 0xa9, 0x30, 0xdd, 0x47, 0x2a, 0x8c,
            0xf6, 0xf7,
        ];
        let (obj, svc_ptr, iid_ptr, out) = (a[0], a[1], a[2], a[3]);
        if obj == 0 || svc_ptr == 0 || iid_ptr == 0 || out == 0 {
            return Ok(0x8000_4003);
        }
        let (mut svc, mut iid) = ([0; 16], [0; 16]);
        if self.memory.read(svc_ptr, &mut svc).is_err()
            || self.memory.read(iid_ptr, &mut iid).is_err()
            || self.memory.write(out, &[0; 8]).is_err()
        {
            return Ok(0x8000_4003);
        }
        let scratch = self.ensure_mf_scratch()?;
        let ptr = |m: &GuestAddressSpace, at| {
            read_u64(m, at).map_err(|_| io::Error::other("invalid COM interface"))
        };
        let slot =
            |m: &GuestAddressSpace, o, index: u64| ptr(m, ptr(m, o)?.wrapping_add(index * 8));
        self.memory
            .write(scratch, &GET_SERVICE)
            .map_err(map_error)?;
        write_u64(&mut self.memory, scratch + 16, 0)?;
        let hr = self.invoke_guest_callback(
            threads,
            slot(&self.memory, obj, 0)?,
            [obj, scratch, scratch + 16, 0],
        )? as u32;
        if hr == 0 {
            let gs = ptr(&self.memory, scratch + 16)?;
            let gs_hr = self.invoke_guest_callback(
                threads,
                slot(&self.memory, gs, 3)?,
                [gs, svc_ptr, iid_ptr, out],
            )? as u32;
            self.invoke_guest_callback(threads, slot(&self.memory, gs, 2)?, [gs, 0, 0, 0])?;
            if gs_hr == 0 {
                return Ok(0);
            }
            if let Some(handled) = self.try_renderer_service(svc, iid, out)? {
                return Ok(handled);
            }
            return Ok(gs_hr.into());
        }
        if let Some(handled) = self.try_renderer_service(svc, iid, out)? {
            return Ok(handled);
        }
        Ok(hr.into())
    }

    // Let Wine own the topology, clock and completion events. Its sample
    // grabber substitutes for native display and audio devices unavailable
    // inside the virtual desktop.
    fn activate_renderer(
        &mut self,
        threads: &mut threads::ThreadTable,
        video: bool,
        args: [u64; 8],
    ) -> io::Result<u64> {
        let (hr, _) = self.activate_renderer_with_cb(threads, video, args)?;
        Ok(hr)
    }

    fn activate_renderer_with_cb(
        &mut self,
        threads: &mut threads::ThreadTable,
        video: bool,
        args: [u64; 8],
    ) -> io::Result<(u64, u64)> {
        let out = args[usize::from(video)];
        if out == 0 || self.memory.write(out, &[0; 8]).is_err() {
            return Ok((0x8000_4003, 0));
        }
        let Some(create) = self
            .modules
            .get("mfplat.dll")
            .and_then(|m| m.exports.get("MFCreateMediaType"))
            .copied()
        else {
            return Ok((0x8000_4001, 0));
        };
        let Some(grab) = self
            .modules
            .get("mf.dll")
            .and_then(|m| m.exports.get("MFCreateSampleGrabberSinkActivate"))
            .copied()
        else {
            return Ok((0x8000_4001, 0));
        };
        let Some(format) = self.media.renderer_format(video) else {
            return Ok((0xc00d_36b4, 0));
        };
        let cb = self
            .fronts
            .as_mut()
            .unwrap()
            .sample_sink(&mut self.memory, video, args[0], format)
            .map_err(io::Error::other)?;
        let result = self.create_grabber(threads, cb, video, out, create, grab)?;
        self.fronts
            .as_mut()
            .unwrap()
            .sample_callback(&mut self.memory, "Release", &[cb, 0, 0, 0, 0, 0, 0, 0], 0)
            .map_err(io::Error::other)?;
        Ok((result, if result == 0 { cb } else { 0 }))
    }

    fn create_grabber(
        &mut self,
        threads: &mut threads::ThreadTable,
        cb: u64,
        video: bool,
        out: u64,
        create: u64,
        grab: u64,
    ) -> io::Result<u64> {
        // IMFAttributes::SetGUID (slot 24) sets the partial sink type.
        // Scratch space belongs to this callback, even on reentrant calls.
        const MAJOR: [u8; 16] = [
            0x8e, 0xa1, 0xeb, 0x48, 0xc9, 0xf8, 0x87, 0x46, 0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9,
            0x6a, 0x8f,
        ];
        const SUB: [u8; 16] = [
            0x9a, 0x4c, 0xe3, 0xf7, 0xe8, 0x42, 0x14, 0x47, 0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c,
            0x35, 0xe5,
        ];
        let major = if video {
            super::wine_media::VIDEO_MAJOR
        } else {
            super::wine_media::AUDIO_MAJOR
        };
        let mut sub = major;
        sub[..4].copy_from_slice(&if video { 22u32 } else { 1u32 }.to_le_bytes());
        let hr = self.invoke_guest_callback(threads, create, [cb + 16, 0, 0, 0])? as u32;
        if hr != 0 {
            return Ok(hr.into());
        }
        let ptr = |m: &GuestAddressSpace, at| {
            read_u64(m, at).map_err(|_| io::Error::other("invalid media type"))
        };
        let mt = ptr(&self.memory, cb + 16)?;
        let vt = ptr(&self.memory, mt)?;
        let set = ptr(&self.memory, vt + 24 * 8)?;
        let release = ptr(&self.memory, vt + 2 * 8)?;
        let mut result = 0;
        for (key, val) in [(MAJOR, major), (SUB, sub)] {
            self.memory.write(cb + 32, &key).map_err(map_error)?;
            self.memory.write(cb + 48, &val).map_err(map_error)?;
            result = self.invoke_guest_callback(threads, set, [mt, cb + 32, cb + 48, 0])? as u32;
            if result != 0 {
                break;
            }
        }
        if result == 0 {
            result = self.invoke_guest_callback(threads, grab, [mt, cb, out, 0])? as u32;
        }
        self.invoke_guest_callback(threads, release, [mt, 0, 0, 0])?;
        Ok(result.into())
    }

    fn invoke_guest_callback(
        &mut self,
        threads: &mut threads::ThreadTable,
        target: u64,
        args: [u64; 4],
    ) -> io::Result<u64> {
        if self.callback_return_thunk == 0 {
            self.callback_return_thunk = self.thunks.alloc(Thunk::CallbackReturn)?;
        }
        let cur_idx = threads.current;
        let saved = threads.slots[cur_idx].state.clone();
        // Keep 32-byte Win64 shadow space and 16-byte stack alignment prior to the return address.
        let new_rsp = ((saved.regs[RSP].wrapping_sub(0x40)) & !0xf).wrapping_sub(0x28);
        write_u64(&mut self.memory, new_rsp, self.callback_return_thunk)?;
        {
            let st = &mut threads.slots[cur_idx].state;
            st.rip = target;
            st.regs[RSP] = new_rsp;
            st.regs[RCX] = args[0];
            st.regs[RDX] = args[1];
            st.regs[R8] = args[2];
            st.regs[R9] = args[3];
        }
        let result = self.run_threads_until(threads, Some((cur_idx, self.callback_return_thunk)));
        threads.current = cur_idx;
        threads.slots[cur_idx].state = saved;
        match result? {
            RunStop::HitStop(rax) => Ok(rax),
            RunStop::Exited(code) => Err(io::Error::other(format!(
                "guest callback exited process with {code}; missing {:?}",
                self.nt.missing
            ))),
        }
    }

    fn dispatch_audio_unix(
        &mut self,
        code: u32,
        args: u64,
        now_us: u64,
    ) -> io::Result<super::wine_audio::AudioCall> {
        let fronts = self
            .fronts
            .as_mut()
            .ok_or_else(|| io::Error::other("audio fronts absent"))?;
        let result = self
            .audio
            .dispatch(&mut self.memory, &mut fronts.audio_out, code, args, now_us)
            .map_err(io::Error::other)?;
        fronts
            .pending_event_signals
            .extend(self.audio.take_signals());
        Ok(result)
    }

    fn poll_waiting_threads(&mut self, threads: &mut threads::ThreadTable) -> io::Result<()> {
        self.media.pump();
        let now = Instant::now();
        for idx in 0..threads.slots.len() {
            if threads.slots[idx].suspend_count != 0 {
                continue;
            }
            match &threads.slots[idx].status {
                threads::ThreadStatus::Ready
                | threads::ThreadStatus::Sleeping { .. }
                | threads::ThreadStatus::WaitingModern { .. }
                | threads::ThreadStatus::WaitingKeyed { .. }
                | threads::ThreadStatus::WaitingAlertById { .. }
                | threads::ThreadStatus::Exited(_) => continue,
                threads::ThreadStatus::Waiting(w) => {
                    let server_state = self.nt.server_wait_poll_state(&w.handles);
                    if let Some((token, periodic)) = server_state
                        && w.server_poll_token == Some(token)
                        && ((!periodic && !self.family_has_child)
                            || w.server_poll_at.is_some_and(|t| {
                                now.saturating_duration_since(t) < Duration::from_millis(1)
                            }))
                    {
                        continue;
                    }
                    let w = w.clone();
                    if let Some(status) = self.evaluate_wait(threads, idx, &w)? {
                        threads.slots[idx].state.regs[0] = u64::from(status);
                        threads.slots[idx].status = threads::ThreadStatus::Ready;
                    } else if let Some((token, _)) = server_state
                        && let threads::ThreadStatus::Waiting(slot_wait) =
                            &mut threads.slots[idx].status
                    {
                        slot_wait.server_poll_token = Some(token);
                        slot_wait.server_poll_at = Some(now);
                    }
                }
                threads::ThreadStatus::WaitingMsgWait {
                    wait,
                    wake_mask,
                    tid,
                } => {
                    let wake_mask = *wake_mask;
                    let tid = *tid;
                    let handle_count = wait.handles.len() as u64;
                    let server_state = self.nt.server_wait_poll_state(&wait.handles);
                    let skip_server_poll = server_state.is_some_and(|(token, periodic)| {
                        wait.server_poll_token == Some(token)
                            && ((!periodic && !self.family_has_child)
                                || wait.server_poll_at.is_some_and(|t| {
                                    now.saturating_duration_since(t) < Duration::from_millis(1)
                                }))
                    });
                    if !wait.handles.is_empty() && !skip_server_poll {
                        let w = wait.clone();
                        if let Some(status) = self.evaluate_wait(threads, idx, &w)? {
                            threads.slots[idx].state.regs[0] = u64::from(status);
                            threads.slots[idx].status = threads::ThreadStatus::Ready;
                            continue;
                        }
                        if let Some((token, _)) = server_state
                            && let threads::ThreadStatus::WaitingMsgWait {
                                wait: slot_wait, ..
                            } = &mut threads.slots[idx].status
                        {
                            slot_wait.server_poll_token = Some(token);
                            slot_wait.server_poll_at = Some(now);
                        }
                    }
                    if self
                        .fronts
                        .as_ref()
                        .is_some_and(|f| f.has_pending_message_for_tid(tid, wake_mask))
                    {
                        threads.slots[idx].state.regs[0] = handle_count;
                        threads.slots[idx].status = threads::ThreadStatus::Ready;
                    }
                }
                threads::ThreadStatus::WaitingUnixMedia { code, args } => {
                    let (code, args) = (*code, *args);
                    if let super::wine_media::MediaCall::Ready(status) = self
                        .media
                        .dispatch_after_pump(&mut self.memory, code, args)
                        .map_err(io::Error::other)?
                    {
                        threads.slots[idx].state.regs[0] = u64::from(status);
                        threads.slots[idx].status = threads::ThreadStatus::Ready;
                    }
                }
                threads::ThreadStatus::WaitingUnixAudio { code, args } => {
                    let (code, args) = (*code, *args);
                    let now_us = self.nt.started.elapsed().as_micros() as u64;
                    if let super::wine_audio::AudioCall::Ready(status) =
                        self.dispatch_audio_unix(code, args, now_us)?
                    {
                        threads.slots[idx].state.regs[0] = u64::from(status);
                        threads.slots[idx].status = threads::ThreadStatus::Ready;
                    }
                }
                threads::ThreadStatus::WaitingMedia {
                    method,
                    args,
                    deadline,
                } => {
                    let (method, args, deadline) = (*method, *args, *deadline);
                    let expired = deadline.is_some_and(|d| now >= d);
                    if let Some(hr) = self.fronts.as_mut().unwrap().poll_media_event(
                        &mut self.memory,
                        &mut self.nt,
                        method,
                        &args,
                        expired,
                    ) {
                        threads.slots[idx].state.regs[0] = hr;
                        threads.slots[idx].status = threads::ThreadStatus::Ready;
                    }
                }
                threads::ThreadStatus::WaitingMessage {
                    msg_ptr,
                    hwnd,
                    min,
                    max,
                    tid,
                } => {
                    let (msg_ptr, hwnd, min, max, tid) = (*msg_ptr, *hwnd, *min, *max, *tid);
                    let Some(fronts) = self.fronts.as_mut() else {
                        continue;
                    };
                    if let Some(ret) = fronts
                        .try_get_message_for_tid(tid, &mut self.memory, msg_ptr, hwnd, min, max)
                        .map_err(io::Error::other)?
                    {
                        threads.slots[idx].state.regs[0] = ret;
                        threads.slots[idx].status = threads::ThreadStatus::Ready;
                    }
                }
            }
        }
        Ok(())
    }

    fn evaluate_wait(
        &mut self,
        threads: &mut threads::ThreadTable,
        waiter_idx: usize,
        wait: &threads::PendingWait,
    ) -> io::Result<Option<u32>> {
        if wait.handles.is_empty() {
            return Ok(Some(threads::STATUS_INVALID_PARAMETER));
        }
        if wait.handles.iter().all(|&h| self.nt.has_sync_object(h))
            && threads.slots[waiter_idx].client.is_some()
        {
            let mut client = threads.slots[waiter_idx].client.take();
            let res = self.nt.poll_sync_handles_immediate(
                &wait.handles,
                wait.wait_all,
                client.as_mut().unwrap(),
            );
            threads.slots[waiter_idx].client = client;
            return match res {
                Ok(0x102) => Ok(None),
                Ok(code) => Ok(Some(code)),
                Err(e) => Err(io::Error::other(e)),
            };
        }
        let mut all_ready = true;
        for (i, &h) in wait.handles.iter().enumerate() {
            let signaled = if let Some(sig) = threads.is_signaled_handle(h) {
                Ok(sig)
            } else if let Some(sig) = self.nt.local_event_signaled(h) {
                Ok(sig)
            } else if self.nt.has_sync_object(h) {
                let mut client = threads.slots[waiter_idx].client.take();
                let res = self.nt.poll_sync_handle(&self.memory, h, client.as_mut());
                threads.slots[waiter_idx].client = client;
                match res {
                    Ok(Some(0)) => Ok(true),
                    Ok(Some(0x102)) => Ok(false),
                    Ok(Some(other)) => Err(other),
                    Ok(None) => Ok(true),
                    Err(e) => return Err(io::Error::other(e)),
                }
            } else {
                // Unknown / legacy dummy handle: treat as signaled to avoid
                // regressing callers using dummy handles (e.g. keyed event/dir).
                Ok(true)
            };
            match signaled {
                Ok(true) => {
                    if !wait.wait_all {
                        self.nt.consume_local_event(h);
                        return Ok(Some(i as u32));
                    }
                }
                Ok(false) => {
                    all_ready = false;
                    if wait.wait_all {
                        return Ok(None);
                    }
                }
                Err(code) => return Ok(Some(code)),
            }
        }
        if wait.wait_all && all_ready {
            for &h in &wait.handles {
                self.nt.consume_local_event(h);
            }
            return Ok(Some(0));
        }
        Ok(None)
    }

    fn dispatch(
        &mut self,
        thunk: Thunk,
        threads: &mut threads::ThreadTable,
    ) -> io::Result<DispatchStep> {
        if let (Thunk::UnixCall, Some(prof)) = (thunk, self.profile.as_mut()) {
            *prof.win.services.entry(("UnixCall", None)).or_default() += 1;
        }
        match thunk {
            Thunk::Syscall => {
                return self.dispatch_syscall(threads);
            }
            Thunk::UnixCall => {
                let t0 = self.profile.as_ref().map(|_| Instant::now());
                let handle = threads.current().state.regs[RCX];
                if handle == super::wine_media::WINEGSTREAMER_UNIXLIB {
                    let code = threads.current().state.regs[RDX] as u32;
                    let args = threads.current().state.regs[R8];
                    let res = self
                        .media
                        .dispatch(&mut self.memory, code, args)
                        .map_err(io::Error::other)?;
                    if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                        prof.record_syscall(t0.elapsed());
                    }
                    match res {
                        super::wine_media::MediaCall::Ready(status) => {
                            threads.current_mut().state.regs[0] = u64::from(status);
                        }
                        super::wine_media::MediaCall::Pending => {
                            ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                            threads.current_mut().status =
                                threads::ThreadStatus::WaitingUnixMedia { code, args };
                            return Ok(DispatchStep::Yield);
                        }
                    }
                } else if self.fronts.is_some()
                    && self
                        .nt
                        .unix_stem(handle)
                        .is_some_and(super::wine_audio::is_audio_unix)
                {
                    let code = threads.current().state.regs[RDX] as u32;
                    let args = threads.current().state.regs[R8];
                    let now_us = self.nt.started.elapsed().as_micros() as u64;
                    let res = self.dispatch_audio_unix(code, args, now_us)?;
                    if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                        prof.record_syscall(t0.elapsed());
                    }
                    match res {
                        super::wine_audio::AudioCall::Ready(status) => {
                            threads.current_mut().state.regs[0] = u64::from(status);
                        }
                        super::wine_audio::AudioCall::Pending => {
                            ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                            threads.current_mut().status =
                                threads::ThreadStatus::WaitingUnixAudio { code, args };
                            return Ok(DispatchStep::Yield);
                        }
                    }
                } else {
                    let mut client = threads.current_mut().client.take();
                    let state = &threads.current().state;
                    let status = self
                        .nt
                        .unix_call(&mut self.memory, state, client.as_mut())
                        .map_err(io::Error::other)?;
                    threads.current_mut().client = client;
                    threads.current_mut().state.regs[0] = u64::from(status);
                    if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                        prof.record_syscall(t0.elapsed());
                    }
                }
            }
            Thunk::CrtMemmove { fallback } => {
                let dst = threads.current().state.regs[RCX];
                let src = threads.current().state.regs[RDX];
                let len = threads.current().state.regs[R8];
                if let Ok(n) = usize::try_from(len)
                    && n <= 256 * 1024 * 1024
                    && self.memory.try_window_copy(src, dst, n)
                {
                    threads.current_mut().state.regs[0] = dst;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                threads.current_mut().state.rip = fallback;
                return Ok(DispatchStep::Continue);
            }
            Thunk::CrtMemset { fallback } => {
                let dst = threads.current().state.regs[RCX];
                let val = threads.current().state.regs[RDX] as u8;
                let len = threads.current().state.regs[R8];
                if let Ok(n) = usize::try_from(len)
                    && n <= 256 * 1024 * 1024
                    && self.memory.try_window_fill(dst, val, n)
                {
                    threads.current_mut().state.regs[0] = dst;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                threads.current_mut().state.rip = fallback;
                return Ok(DispatchStep::Continue);
            }
            Thunk::MfCopyImage { fallback } => {
                let a = win64_args(&self.memory, &threads.current().state);
                let dst = a[0];
                let dst_stride = i64::from(a[1] as i32);
                let src = a[2];
                let src_stride = i64::from(a[3] as i32);
                let width = a[4] as u32 as usize;
                let lines = a[5] as u32 as usize;
                if dst != 0
                    && src != 0
                    && width.saturating_mul(lines) <= 256 * 1024 * 1024
                    && self
                        .memory
                        .try_window_copy_2d(dst, dst_stride, src, src_stride, width, lines)
                {
                    threads.current_mut().state.regs[0] = 0;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                threads.current_mut().state.rip = fallback;
                return Ok(DispatchStep::Continue);
            }
            Thunk::Front(call) => {
                let args = win64_args(&self.memory, &threads.current().state);
                if let FrontCall::MfVideo(method) = call {
                    let result = self.video_renderer(threads, method, args)?;
                    threads.current_mut().state.regs[0] = result;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                if call == FrontCall::MfGetService {
                    let result = self.mf_get_service(threads, args)?;
                    threads.current_mut().state.regs[0] = result;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                if call == FrontCall::MfCreateMediaSession {
                    let result = self.mf_create_media_session(threads, args)?;
                    threads.current_mut().state.regs[0] = result;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                if call == FrontCall::MfSessionGetService {
                    let result = self.mf_session_get_service(threads, args)?;
                    threads.current_mut().state.regs[0] = result;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                if let FrontCall::MfRenderer(video) = call {
                    let result = self.activate_renderer(threads, video, args)?;
                    threads.current_mut().state.regs[0] = result;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                if call == FrontCall::CoCreateInstance
                    && let Some(trampoline) = self.co_create_trampoline
                {
                    const EVR_CLSID: [u8; 16] = [
                        0x6c, 0x74, 0x10, 0xfa, 0x63, 0x9b, 0x6c, 0x4b, 0xbc, 0x49, 0xfc, 0x30,
                        0x0e, 0xa5, 0xf2, 0x56,
                    ];
                    let mut cls = [0u8; 16];
                    let read_cls = args[0] != 0 && self.memory.read(args[0], &mut cls).is_ok();
                    if read_cls && cls == EVR_CLSID {
                        let result = self.video_renderer(
                            threads,
                            "Create",
                            [args[3], args[4], 0, 0, 0, 0, 0, 0],
                        )?;
                        threads.current_mut().state.regs[0] = result;
                        ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                        return Ok(DispatchStep::Continue);
                    }
                    let is_graph = read_cls && adv_dx::dshow::is_filter_graph(&cls);
                    if !is_graph {
                        threads.current_mut().state.rip = trampoline;
                        return Ok(DispatchStep::Continue);
                    }
                }
                if call == FrontCall::UserGetMessage {
                    return self.dispatch_get_message(threads, &args, false);
                }
                if call == FrontCall::UserMsgWaitForMultipleObjectsEx {
                    return self.dispatch_msg_wait(threads, &args, false);
                }
                if call == FrontCall::UserDispatchMessage {
                    let value = self.dispatch_msg_ptr_wndproc(threads, args[0])?;
                    threads.current_mut().state.regs[0] = value;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                if matches!(
                    call,
                    FrontCall::UserSendMessage | FrontCall::UserSendMessageA
                ) {
                    let value = self.dispatch_send_message(
                        threads,
                        args[0],
                        args[1] as u32,
                        args[2],
                        args[3],
                        call == FrontCall::UserSendMessage,
                    )?;
                    threads.current_mut().state.regs[0] = value;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                if call == FrontCall::UserCallWindowProc {
                    let value = if args[0] != 0 {
                        self.invoke_guest_callback(
                            threads,
                            args[0],
                            [args[1], u64::from(args[2] as u32), args[3], args[4]],
                        )?
                    } else {
                        0
                    };
                    threads.current_mut().state.regs[0] = value;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                if matches!(
                    call,
                    FrontCall::UserCreateWindow | FrontCall::UserCreateWindowA
                ) {
                    let rsp = threads.current().state.regs[RSP];
                    let value = self.dispatch_create_window(
                        threads,
                        call,
                        &args,
                        [
                            read_u64(&self.memory, rsp + 0x60).unwrap_or(0),
                            read_u64(&self.memory, rsp + 0x58).unwrap_or(0),
                            read_u64(&self.memory, rsp + 0x50).unwrap_or(0),
                            read_u64(&self.memory, rsp + 0x48).unwrap_or(0),
                        ],
                    )?;
                    threads.current_mut().state.regs[0] = value;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                if matches!(call, FrontCall::DsEnumerateA | FrontCall::DsEnumerateW) {
                    let value = self.dispatch_ds_enumerate(
                        threads,
                        &args,
                        call == FrontCall::DsEnumerateW,
                    )?;
                    threads.current_mut().state.regs[0] = value;
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                let tid = threads.current().tid;
                let t0 = self.profile.as_ref().map(|_| Instant::now());
                let fronts = self
                    .fronts
                    .as_mut()
                    .ok_or_else(|| unsupported("Win64 fronts are not installed"))?;
                fronts.set_current_tid(tid);
                let presented_before = fronts.presented();
                #[cfg(feature = "gpu")]
                {
                    let wait_deadline = self.limit.map(|l| self.nt.started + l);
                    let closed = self.host.as_ref().and_then(|h| h.closed.clone());
                    fronts.set_modern_wait_bounds(wait_deadline, closed);
                }
                let dispatch_res = match call {
                    FrontCall::Graph(method @ ("GetEvent" | "WaitForCompletion")) => {
                        let timeout = args[if method == "GetEvent" { 4 } else { 1 }] as u32;
                        let Some(result) = fronts.poll_media_event(
                            &mut self.memory,
                            &mut self.nt,
                            method,
                            &args,
                            timeout == 0,
                        ) else {
                            let deadline = (timeout != u32::MAX)
                                .then(|| Instant::now() + Duration::from_millis(timeout.into()));
                            ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                            threads.current_mut().status = threads::ThreadStatus::WaitingMedia {
                                method,
                                args,
                                deadline,
                            };
                            return Ok(DispatchStep::Yield);
                        };
                        Ok(result)
                    }
                    #[cfg(feature = "gpu")]
                    FrontCall::Modern(face, method) => {
                        let mut full = [0u64; 12];
                        full[..8].copy_from_slice(&args);
                        let sp = threads.current().state.regs[RSP];
                        for i in 0..4 {
                            full[8 + i] =
                                read_u64(&self.memory, sp + 0x48 + i as u64 * 8).unwrap_or(0);
                        }
                        let ret = read_u64(&self.memory, sp).unwrap_or(0);
                        let caller = matches!(method, "CreateTexture2D" | "CreateTexture3D")
                            .then(|| {
                                self.nt
                                    .module_for_address(ret)
                                    .map(|(name, _)| name.to_string())
                            })
                            .flatten();
                        let xmm = std::array::from_fn(|i| {
                            u32::from_le_bytes(
                                threads.current().state.xmm[i][..4].try_into().unwrap(),
                            )
                        });
                        let res = match fronts.modern_call_cooperative(
                            &mut self.memory,
                            face,
                            method,
                            &full,
                            &xmm,
                            caller.as_deref(),
                        ) {
                            Ok(super::wine_fronts::ModernOutcome::YieldUntil(until)) => {
                                if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                                    prof.record_front(call, t0.elapsed());
                                }
                                threads.current_mut().status =
                                    threads::ThreadStatus::WaitingModern { until };
                                return Ok(DispatchStep::Yield);
                            }
                            Ok(super::wine_fronts::ModernOutcome::Return(hr)) => Ok(hr),
                            Err(e) => Err(e),
                        };
                        if super::wine_fronts::input_trace_enabled()
                            && let Ok(hr) = res
                            && (hr as u32) >= 0x8000_0000
                        {
                            eprintln!("[win64-input] modern {face}::{method} -> {hr:#x}");
                        }
                        if method == "GetResourceMinLOD"
                            && let Ok(bits) = res
                        {
                            let mut reg = [0u8; 16];
                            reg[..4].copy_from_slice(&(bits as u32).to_le_bytes());
                            threads.current_mut().state.xmm[0] = reg;
                        }
                        res
                    }
                    FrontCall::MfCallback(method) => fronts.sample_callback(
                        &mut self.memory,
                        method,
                        &args,
                        self.nt.started.elapsed().as_micros() as u64,
                    ),
                    FrontCall::MfAudioVol(method) => {
                        let xmm1 = f32::from_le_bytes(
                            threads.current().state.xmm[1][..4].try_into().unwrap(),
                        );
                        let xmm2 = f32::from_le_bytes(
                            threads.current().state.xmm[2][..4].try_into().unwrap(),
                        );
                        fronts.audio_volume_call(&mut self.memory, method, &args, xmm1, xmm2)
                    }
                    FrontCall::Graph(method) => {
                        fronts.graph_call(&mut self.memory, &mut self.nt, method, &args)
                    }
                    _ => fronts.dispatch(call, &mut self.memory, &args),
                };
                if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                    let now = Instant::now();
                    prof.record_front(call, now.duration_since(t0));
                    // A single scheduler quantum may submit several frames.
                    prof.pacing.observe(now, fronts.presented(), &prof.total);
                }
                let mut value = match dispatch_res {
                    Ok(value) => value,
                    Err(error) if guest_memory_fault(&error) => 0,
                    Err(error) => return Err(io::Error::other(error)),
                };
                if matches!(
                    call,
                    FrontCall::UserMessageBoxA | FrontCall::UserMessageBoxW
                ) && let Some(host) = self.host.as_ref()
                    && let Some(dialogs) = &host.dialogs
                {
                    let wide = call == FrontCall::UserMessageBoxW;
                    let dialog = WineMessageBox {
                        text: message_string_cp(&self.memory, args[1], wide, self.codepage)
                            .unwrap_or_default(),
                        caption: message_string_cp(&self.memory, args[2], wide, self.codepage)
                            .unwrap_or_default(),
                        flags: args[3] as u32,
                    };
                    value = 0;
                    if dialogs.send(dialog).is_ok() {
                        fronts.release_host_input();
                        (host.wake)();
                        // The sheet owns input until dismissal. A window close must
                        // still release the worker before the host joins it.
                        loop {
                            match host.events.recv() {
                                Ok(WineHostEvent::MessageBoxResult(id)) => {
                                    value = id.into();
                                    break;
                                }
                                Ok(WineHostEvent::Close) | Err(_) => {
                                    self.host_closed = true;
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                threads.current_mut().state.regs[0] = value;
                let presented_now = fronts.presented();
                let should_yield = presented_now != presented_before
                    || matches!(call, FrontCall::DevPresent | FrontCall::ChainPresent);
                #[cfg(feature = "gpu")]
                let should_yield =
                    should_yield || matches!(call, FrontCall::Modern(_, "Present" | "Present1"));
                if should_yield {
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Yield);
                }
            }
            Thunk::ReturnZero => threads.current_mut().state.regs[0] = 0,
            Thunk::CallbackReturn => return Ok(DispatchStep::Continue),
        }
        ret_from_thunk(&self.memory, &mut threads.current_mut().state);
        Ok(DispatchStep::Continue)
    }

    fn dispatch_thread_op(
        &mut self,
        op: threads::ThreadOp,
        threads: &mut threads::ThreadTable,
    ) -> io::Result<DispatchStep> {
        let mut advance = true;
        let status: u32 = match op {
            ThreadOp::CreateThreadEx { args } => threads.create_worker(&mut self.memory, &args)?,
            ThreadOp::OpenThread {
                handle_out,
                client_id_ptr,
            } => threads.open_thread(&mut self.memory, handle_out, client_id_ptr)?,
            ThreadOp::SuspendThread {
                handle,
                prev_count_ptr,
            } => {
                if self.nt.is_child_handle(handle) {
                    if prev_count_ptr != 0 {
                        let _ = write_u32(&mut self.memory, prev_count_ptr, 0);
                    }
                    threads::STATUS_SUCCESS
                } else {
                    threads.suspend(&mut self.memory, handle, prev_count_ptr)?
                }
            }
            ThreadOp::ResumeThread {
                handle,
                prev_count_ptr,
            } => {
                if self.nt.is_child_handle(handle) {
                    if prev_count_ptr != 0 {
                        let _ = write_u32(&mut self.memory, prev_count_ptr, 1);
                    }
                    threads::STATUS_SUCCESS
                } else {
                    threads.resume(&mut self.memory, handle, prev_count_ptr)?
                }
            }
            ThreadOp::TerminateThread { handle, exit_code } => {
                match threads.terminate_thread(&mut self.memory, handle, exit_code)? {
                    Ok(Some(code)) => {
                        self.nt.note_sync_global_change();
                        return Ok(DispatchStep::Exit(code));
                    }
                    Ok(None) => {
                        self.nt.note_sync_global_change();
                        if !threads.current().is_alive() {
                            return Ok(DispatchStep::Yield);
                        }
                        threads::STATUS_SUCCESS
                    }
                    Err(code) => code,
                }
            }
            ThreadOp::TerminateProcess { handle, exit_code } => {
                if let Some(code) = threads.terminate_process(handle, exit_code) {
                    return Ok(DispatchStep::Exit(code));
                }
                threads::STATUS_SUCCESS
            }
            ThreadOp::GetContext { handle, ctx_ptr } => {
                threads.get_context(&mut self.memory, handle, ctx_ptr)?
            }
            ThreadOp::SetContext { handle, ctx_ptr } => {
                threads.set_context(&self.memory, handle, ctx_ptr)?
            }
            ThreadOp::QueryInfo {
                handle,
                class,
                info_ptr,
                len,
                ret_len_ptr,
            } => threads.query_info(&mut self.memory, handle, class, info_ptr, len, ret_len_ptr)?,
            ThreadOp::SetInfo { .. } => threads::STATUS_SUCCESS,
            ThreadOp::GetNextThread { prev, out_handle } => {
                threads.get_next_thread(&mut self.memory, prev, out_handle)?
            }
            ThreadOp::AlertThread { handle } => threads.alert_thread(handle),
            ThreadOp::TestAlert => threads.test_alert(),
            ThreadOp::QueueApc {
                handle,
                routine,
                arg1,
                arg2,
                arg3,
            } => threads.queue_apc(
                handle,
                threads::QueuedApc {
                    routine,
                    arg1,
                    arg2,
                    arg3,
                },
            ),
            ThreadOp::WaitKeyed {
                handle,
                key,
                alertable,
                timeout_ptr,
                is_release,
            } => {
                let deadline =
                    match threads::parse_nt_timeout(&self.memory, timeout_ptr, Instant::now()) {
                        Ok(d) => d,
                        Err(code) => {
                            threads.current_mut().state.regs[0] = u64::from(code);
                            advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                            return Ok(DispatchStep::Continue);
                        }
                    };
                match threads.keyed_op(handle, key, alertable, deadline, is_release) {
                    Some(code) => code,
                    None => {
                        advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                        return Ok(DispatchStep::Yield);
                    }
                }
            }
            ThreadOp::WaitAlertById {
                address,
                timeout_ptr,
            } => {
                let deadline =
                    match threads::parse_nt_timeout(&self.memory, timeout_ptr, Instant::now()) {
                        Ok(d) => d,
                        Err(code) => {
                            threads.current_mut().state.regs[0] = u64::from(code);
                            advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                            return Ok(DispatchStep::Continue);
                        }
                    };
                match threads.wait_alert_by_id(address, deadline) {
                    Some(code) => code,
                    None => {
                        advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                        return Ok(DispatchStep::Yield);
                    }
                }
            }
            ThreadOp::AlertById { tid } => {
                let (status, woke) = threads.alert_by_id(tid);
                if woke {
                    threads.current_mut().state.regs[0] = u64::from(status);
                    advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Yield);
                }
                status
            }
            ThreadOp::AlertMultipleById { tids_ptr, count } => {
                let mut res = threads::STATUS_SUCCESS;
                let mut any_woke = false;
                for i in 0..count.min(64) {
                    if let Ok(tid_val) = read_u64(&self.memory, tids_ptr + u64::from(i) * 8) {
                        let (s, woke) = threads.alert_by_id(tid_val as u32);
                        any_woke |= woke;
                        if s != threads::STATUS_SUCCESS {
                            res = s;
                        }
                    }
                }
                if any_woke {
                    threads.current_mut().state.regs[0] = u64::from(res);
                    advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Yield);
                }
                res
            }
            ThreadOp::DuplicateHandle {
                src_process,
                src_handle,
                dst_process,
                dst_handle_ptr,
                access,
                attributes,
                options,
            } => {
                advance = true;
                let close_source = options & 1 != 0;
                if !threads::is_current_process(src_process)
                    || !(threads::is_current_process(dst_process)
                        || (dst_process == 0 && close_source))
                {
                    threads::STATUS_INVALID_HANDLE
                } else if dst_handle_ptr != 0
                    && self
                        .memory
                        .check(dst_handle_ptr, 8, adv_cpu::amd64::Access::Write)
                        .is_err()
                {
                    threads::STATUS_ACCESS_VIOLATION
                } else if dst_process == 0 && close_source && dst_handle_ptr == 0 {
                    if threads::is_current_process(src_handle)
                        || threads::is_current_thread(src_handle)
                        || threads.close_handle(&mut self.memory, src_handle)
                    {
                        threads::STATUS_SUCCESS
                    } else {
                        let mut client = threads.current_mut().client.take();
                        let res = self
                            .nt
                            .close_nt_handle(src_handle, client.as_mut())
                            .map_err(io::Error::other)?;
                        threads.current_mut().client = client;
                        res
                    }
                } else if threads::is_current_process(src_handle) {
                    if dst_handle_ptr != 0 {
                        write_u64(&mut self.memory, dst_handle_ptr, u64::MAX)?;
                    }
                    threads::STATUS_SUCCESS
                } else if threads.is_thread_handle(src_handle) {
                    match threads.duplicate_thread_handle(src_handle) {
                        Some(new_handle) => {
                            if close_source && !threads::is_current_thread(src_handle) {
                                threads.close_handle(&mut self.memory, src_handle);
                            }
                            if dst_handle_ptr != 0 {
                                write_u64(&mut self.memory, dst_handle_ptr, new_handle)?;
                            }
                            threads::STATUS_SUCCESS
                        }
                        None => threads::STATUS_INVALID_HANDLE,
                    }
                } else {
                    let mut client = threads.current_mut().client.take();
                    let res = self
                        .nt
                        .duplicate_nt_handle(
                            src_handle,
                            access,
                            attributes,
                            options,
                            client.as_mut(),
                        )
                        .map_err(io::Error::other)?;
                    threads.current_mut().client = client;
                    match res {
                        Ok(new_handle) => {
                            if dst_handle_ptr != 0 {
                                write_u64(&mut self.memory, dst_handle_ptr, new_handle)?;
                            }
                            threads::STATUS_SUCCESS
                        }
                        Err(code) => code,
                    }
                }
            }
            ThreadOp::RaiseException {
                exc_rec_ptr,
                ctx_ptr,
                first_chance,
            } => {
                if ctx_ptr != 0 {
                    let mut restored = threads.current().state.clone();
                    super::seh::read_context(&self.memory, ctx_ptr, &mut restored)?;
                    threads.current_mut().state = restored;
                }
                let mut hdr = [0u8; 0x20];
                self.memory.read(exc_rec_ptr, &mut hdr).map_err(map_error)?;
                let code = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
                let flags = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
                let address = u64::from_le_bytes(hdr[0x10..0x18].try_into().unwrap());
                let count =
                    u32::from_le_bytes(hdr[0x18..0x1c].try_into().unwrap()).min(15) as usize;
                let mut params = Vec::with_capacity(count);
                for i in 0..count {
                    params.push(
                        read_u64(&self.memory, exc_rec_ptr + 0x20 + i as u64 * 8).unwrap_or(0),
                    );
                }
                let fault_rip = if address != 0 {
                    address
                } else {
                    threads.current().state.rip
                };
                if first_chance
                    && self.dispatch_exception(threads, code, flags, fault_rip, &params)?
                {
                    return Ok(DispatchStep::Continue);
                }
                return Err(io::Error::other(format!(
                    "unhandled Win64 NtRaiseException {code:#x} (fault_rip={fault_rip:#x}, params={params:x?})"
                )));
            }
        };
        threads.current_mut().state.regs[0] = u64::from(status);
        if advance {
            advance_after_syscall(&self.memory, &mut threads.current_mut().state);
        }
        Ok(DispatchStep::Continue)
    }

    fn win32k(&mut self, tid: u32, state: &ScalarState) -> Result<u64, String> {
        let number = state.regs[0] as usize;
        let Some(&(name, _)) = WIN32K.get(number - 0x1000) else {
            self.nt.note_missing(format!("syscall {number}"));
            return Ok(0);
        };
        let args = win64_args(&self.memory, state);
        let fronts = self
            .fronts
            .as_mut()
            .ok_or_else(|| "Win64 fronts are not installed".to_string())?;
        fronts.set_current_tid(tid);
        let call = match name {
            "NtUserGetDpiForMonitor" => {
                if args[1] as u32 > 2
                    || args[2..4].iter().any(|&p| {
                        p == 0
                            || self
                                .memory
                                .check(p, 4, adv_cpu::amd64::Access::Write)
                                .is_err()
                    })
                {
                    return Ok(0);
                }
                for &p in &args[2..4] {
                    self.memory
                        .write(p, &96u32.to_le_bytes())
                        .map_err(|e| format!("{e:?}"))?;
                }
                return Ok(1);
            }
            "NtGdiDdDDIOpenAdapterFromLuid"
            | "NtGdiDdDDICloseAdapter"
            | "NtGdiDdDDICreateDevice"
            | "NtGdiDdDDIDestroyDevice" => return fronts.kmt(&mut self.memory, name, args[0]),
            "NtUserGetSystemDpiForProcess" => return Ok(96),
            "NtUserSetProcessDpiAwarenessContext" => {
                return Ok(u64::from(fronts.set_process_dpi(args[0] as u32)));
            }
            "NtUserGetProcessDpiAwarenessContext" => {
                return Ok(u64::from(fronts.process_dpi(args[0])));
            }
            "NtUserInitializeClientPfnArrays" => {
                return Ok(fronts.init_client_pfn_arrays(&self.memory, args[0], args[1]));
            }
            "NtUserInitialize" => return Ok(0),
            "NtUserGetClassInfoEx" => {
                return fronts.get_class_info_ex(&mut self.memory, args[1], args[2]);
            }
            "NtUserGetClassName" => {
                return fronts.get_class_name(&mut self.memory, args[0], args[2]);
            }
            "NtUserInternalGetWindowText" => {
                return fronts.internal_get_window_text(
                    &mut self.memory,
                    args[0],
                    args[1],
                    args[2] as i32,
                );
            }
            "NtUserBuildHwndList" => {
                return fronts.build_hwnd_list(&mut self.memory, &args);
            }
            "NtUserNotifyWinEvent" | "NtUserUnregisterClass" => return Ok(1),
            "NtGdiOpenDCW" | "NtGdiCreateCompatibleDC" => FrontCall::GdiCreateCompatibleDc,
            "NtGdiCreatePatternBrushInternal" => {
                return fronts.create_pattern_brush(&mut self.memory, args[0]);
            }
            "NtUserSystemParametersInfo" | "NtUserSystemParametersInfoForDpi" => {
                return win32k_system_parameters_info(
                    fronts,
                    &mut self.memory,
                    args[0] as u32,
                    args[1] as u32,
                    args[2],
                );
            }
            "NtUserSetWindowPos" => {
                return fronts.set_window_pos(
                    &mut self.memory,
                    args[0],
                    args[2] as i32,
                    args[3] as i32,
                    args[4] as i32,
                    args[5] as i32,
                    args[6] as u32,
                );
            }
            "NtUserMoveWindow" => {
                return fronts.set_window_pos(
                    &mut self.memory,
                    args[0],
                    args[1] as i32,
                    args[2] as i32,
                    args[3] as i32,
                    args[4] as i32,
                    0,
                );
            }
            "NtUserCallNoParam" => {
                return win32k_call_no_param(fronts, &mut self.memory, args[0] as u32);
            }
            "NtUserCallOneParam" => {
                return win32k_call_one_param(fronts, &mut self.memory, args[0], args[1] as u32);
            }
            "NtUserCallTwoParam" => {
                return win32k_call_two_param(
                    fronts,
                    &mut self.memory,
                    args[0],
                    args[1],
                    args[2] as u32,
                );
            }
            "NtUserCallHwnd" => {
                return Ok(win32k_call_hwnd(fronts, args[0], args[1] as u32));
            }
            "NtUserCallHwndParam" => {
                return win32k_call_hwnd_param(
                    fronts,
                    state.gs_base,
                    &mut self.memory,
                    args[0],
                    args[1],
                    args[2] as u32,
                );
            }
            "NtUserSetWindowLongPtr" | "NtUserSetWindowLong" => {
                return Ok(fronts.set_window_long_ptr(args[0], args[1] as i32, args[2]));
            }
            // These calls return a Win32 error code; returning 0 promises the caller
            // that the path and mode counts were initialized.
            "NtUserGetDisplayConfigBufferSizes" | "NtUserQueryDisplayConfig" => return Ok(50),
            "NtUserEnumDisplaySettings" => {
                return enum_display_settings(&mut self.memory, args[1] as u32, args[2]);
            }
            "NtUserEnumDisplayDevices" => {
                return win32k_enum_display_devices(
                    &mut self.memory,
                    args[0],
                    args[1] as u32,
                    args[2],
                );
            }
            "NtUserEnableWindow" => {
                return Ok(fronts.enable_window(args[0], args[1] != 0));
            }
            "NtUserRedrawWindow" => return Ok(1),
            "NtUserModifyUserStartupInfoFlags" => return Ok(0),
            "NtUserRegisterClassExWOW" => {
                return fronts.register_class_ex(&self.memory, args[0], args[1]);
            }
            "NtUserGetKeyboardLayout" => {
                let lcid = u64::from(crate::codepage::locale(self.codepage));
                return Ok((lcid << 16) | lcid);
            }
            "NtUserGetKeyNameText" => {
                return Ok(key_name_text(
                    &mut self.memory,
                    args[0] as u32,
                    args[1],
                    args[2] as i32,
                ));
            }
            "NtUserGetForegroundWindow" => return Ok(fronts.active_window()),
            "NtUserSetForegroundWindow" => return Ok(fronts.set_foreground_window(args[0])),
            "NtUserSetActiveWindow" | "NtUserSetFocus" => return Ok(fronts.set_focus(args[0])),
            "NtUserSetCapture" => return Ok(fronts.set_capture(args[0])),
            "NtUserReleaseCapture" => return Ok(fronts.release_capture()),
            "NtUserGetAncestor" => {
                return Ok(fronts.get_ancestor(args[0], args[1] as u32));
            }
            "NtUserWindowFromPoint" => {
                return Ok(fronts.window_from_point(args[0] as i32, args[1] as i32));
            }
            "NtUserChildWindowFromPointEx" | "NtUserRealChildWindowFromPoint" => {
                return Ok(fronts.child_window_from_point(args[0], args[1] as i32, args[2] as i32));
            }
            "NtUserTrackMouseEvent" => return Ok(1),
            "NtUserGetWindowPlacement" => {
                return fronts.get_window_placement(&mut self.memory, args[0], args[1]);
            }
            "NtUserGetGUIThreadInfo" => {
                return fronts.get_gui_thread_info(&mut self.memory, args[0] as u32, args[1]);
            }
            "NtUserSetCursorPos" => {
                return Ok(fronts.set_cursor_pos(args[0] as i32, args[1] as i32));
            }
            "NtUserShowCursor" => return Ok(fronts.show_cursor(args[0] as u32 != 0)),
            "NtUserGetCursorInfo" => {
                return fronts.get_cursor_info(&mut self.memory, args[0]);
            }
            "NtUserGetQueueStatus" => {
                return Ok(u64::from(fronts.queue_status_for_tid(tid, args[0] as u32)));
            }
            "NtUserGetQueueStatusReadonly" => {
                return Ok(u64::from(fronts.queue_status_for_tid(tid, 0xffff)));
            }
            "NtUserCreateMenu" | "NtUserCreatePopupMenu" => return Ok(fronts.create_menu()),
            "NtUserDestroyMenu" => return Ok(fronts.destroy_menu(args[0])),
            "NtUserCreateAcceleratorTable" => return Ok(fronts.create_accelerator_table()),
            "NtUserDestroyAcceleratorTable" => {
                return Ok(fronts.destroy_accelerator_table(args[0]));
            }
            "NtUserThunkedMenuInfo" | "NtUserThunkedMenuItemInfo" => return Ok(1),
            "NtUserDeleteMenu" | "NtUserRemoveMenu" => return Ok(1),
            "NtUserSetMenu" => return Ok(1),
            "NtUserTranslateAccelerator" => return Ok(0),
            "NtUserCopyAcceleratorTable" => {
                if args[2] != 0 {
                    let _ = write_u32(&mut self.memory, args[2], 0);
                }
                return Ok(0);
            }
            "NtUserGetThreadState" => {
                return Ok(match args[0] as u32 {
                    0 => fronts.focus_window(),
                    1 => fronts.active_window(),
                    2 => fronts.capture_window(),
                    9 => u64::from(fronts.message_tick_ms()),
                    10 => 1,
                    _ => 0,
                });
            }
            "NtUserQueryWindow" => {
                return Ok(win32k_query_window(
                    fronts,
                    &self.memory,
                    state.gs_base,
                    args[0],
                    args[1] as u32,
                ));
            }
            "NtUserGetSystemMenu" => return Ok(if args[1] != 0 { 0 } else { 0x10001 }),
            "NtUserEnableMenuItem" | "NtUserAssociateInputContext" => return Ok(0),
            "NtUserSetTimer" => {
                return Ok(fronts.set_timer(args[0], args[1], args[2] as u32, args[3]));
            }
            "NtUserSetSystemTimer" => {
                return Ok(fronts.set_timer(args[0], args[1], args[2] as u32, 0));
            }
            "NtUserKillTimer" | "NtUserKillSystemTimer" => {
                return Ok(fronts.kill_timer(args[0], args[1]));
            }
            "NtGdiGetDCDword" => return Ok(1),
            "NtGdiHfontCreate" => return Ok(fronts.create_font(&self.memory, args[0])),
            "NtGdiSelectFont" => return Ok(fronts.select_font(args[0], args[1])),
            "NtGdiGetGlyphOutline" => FrontCall::GdiGetGlyphOutlineW,
            "NtGdiGetTextMetricsW" if args[2] as u32 >= 60 => FrontCall::GdiGetTextMetricsW,
            "NtGdiGetTextExtentExW" => {
                return Ok(fronts.get_text_extent_ex_w(&mut self.memory, &args));
            }
            "NtGdiEnumFonts" => {
                return win32k_enum_fonts(
                    &mut self.memory,
                    args[3] as u32,
                    args[4],
                    args[5] as u32,
                    args[6],
                    args[7],
                );
            }
            "NtGdiGetOutlineTextMetricsInternalW" => {
                return win32k_get_outline_text_metrics(&mut self.memory, args[1] as u32, args[2]);
            }
            "NtGdiGetCharABCWidthsW" => {
                return win32k_get_char_abc_widths(
                    &mut self.memory,
                    args[1] as u32,
                    args[2] as u32,
                    args[3],
                    args[4] as u32,
                    args[5],
                );
            }
            "NtUserFindExistingCursorIcon" => return Ok(fronts.find_cursor(args[2])),
            "NtUserSetCursorIconData" => {
                return fronts.set_cursor_data(&self.memory, args[0], args[3]);
            }
            "NtUserDestroyCursor" => return Ok(fronts.destroy_cursor(args[0])),
            "NtUserGetIconSize" => {
                return write_icon_size(&mut self.memory, args[2], args[3]);
            }
            "NtGdiCreateBitmap" => {
                return fronts.create_bitmap(&mut self.memory, args[0] as u32, args[1] as u32);
            }
            "NtGdiCreateCompatibleBitmap" => {
                return fronts.create_bitmap(&mut self.memory, args[1] as u32, args[2] as u32);
            }
            "NtGdiGetDCObject" => {
                return fronts.create_bitmap(&mut self.memory, 64, 64);
            }
            "NtGdiExtGetObjectW" => {
                if let Some(written) =
                    fronts.write_font_object(&mut self.memory, args[0], args[1] as u32, args[2])?
                {
                    return Ok(written);
                }
                return fronts.write_bitmap_object(
                    &mut self.memory,
                    args[0],
                    args[1] as u32,
                    args[2],
                );
            }
            "NtGdiGetDeviceCaps" => FrontCall::GdiGetDeviceCaps,
            "NtGdiCreateDIBSection" => FrontCall::GdiCreateDibSection,
            "NtGdiBitBlt" => FrontCall::GdiBitBlt,
            "NtGdiPatBlt" => FrontCall::GdiPatBlt,
            "NtGdiDeleteObjectApp" => FrontCall::GdiDeleteObject,
            "NtUserGetDC" | "NtUserGetDCEx" | "NtUserGetWindowDC" => FrontCall::UserGetDc,
            "NtUserReleaseDC" => FrontCall::UserReleaseDc,
            "NtUserGetCursorPos" => FrontCall::UserGetCursorPos,
            "NtUserGetKeyState" => FrontCall::UserGetKeyState,
            "NtUserGetAsyncKeyState" => FrontCall::UserGetAsyncKeyState,
            "NtUserGetKeyboardState" => FrontCall::UserGetKeyboardState,
            "NtUserRegisterRawInputDevices" => FrontCall::UserRegisterRawInputDevices,
            "NtUserGetRawInputData" => FrontCall::UserGetRawInputData,
            "NtUserGetRawInputBuffer" => FrontCall::UserGetRawInputBuffer,
            "NtUserGetRawInputDeviceInfo" => FrontCall::UserGetRawInputDeviceInfo,
            "NtUserGetRawInputDeviceList" => FrontCall::UserGetRawInputDeviceList,
            "NtUserGetRegisteredRawInputDevices" => FrontCall::UserGetRegisteredRawInputDevices,
            "NtUserMsgWaitForMultipleObjectsEx" => FrontCall::UserMsgWaitForMultipleObjectsEx,
            "NtUserCreateWindowEx" => {
                let height = read_u64(&self.memory, state.regs[RSP] + 0x48).unwrap_or(0);
                let class_arg = if args[1] >= 0x10000 {
                    let buf = read_u64(&self.memory, args[1] + 8).unwrap_or(0);
                    if buf != 0 { buf } else { args[1] }
                } else {
                    args[1]
                };
                let translated = [
                    args[0], class_arg, args[3], args[4], args[5], args[6], args[7], height,
                ];
                return match fronts.dispatch(
                    FrontCall::UserCreateWindow,
                    &mut self.memory,
                    &translated,
                ) {
                    Ok(value) => Ok(value),
                    Err(error) if guest_memory_fault(&error) => Ok(0),
                    Err(error) => Err(error),
                };
            }
            "NtUserShowWindow" => FrontCall::UserShowWindow,
            "NtUserDestroyWindow" => FrontCall::UserDestroyWindow,
            "NtUserPeekMessage" => FrontCall::UserPeekMessage,
            "NtUserPostMessage" => FrontCall::UserPostMessage,
            "NtUserPostQuitMessage" => FrontCall::UserPostQuitMessage,
            "NtUserTranslateMessage" | "NtUserCallMsgFilter" => return Ok(0),
            "NtUserInvalidateRect" => return Ok(1),
            "NtUserGetDoubleClickTime" => return Ok(500),
            "NtUserGetProp" => return Ok(fronts.get_prop(&self.memory, args[0], args[1])),
            "NtUserSetProp" => {
                return Ok(fronts.set_prop(&self.memory, args[0], args[1], args[2]));
            }
            "NtUserRemoveProp" => return Ok(fronts.remove_prop(&self.memory, args[0], args[1])),
            "NtUserRegisterWindowMessage" => {
                return Ok(fronts.register_window_message(&self.memory, args[0]));
            }
            _ => {
                self.nt.note_missing(name);
                return Ok(0);
            }
        };
        match fronts.dispatch(call, &mut self.memory, &args) {
            Ok(value) => Ok(value),
            Err(error) if guest_memory_fault(&error) => Ok(0),
            Err(error) => Err(error),
        }
    }

    fn dispatch_get_message(
        &mut self,
        threads: &mut threads::ThreadTable,
        args: &[u64; 8],
        via_syscall: bool,
    ) -> io::Result<DispatchStep> {
        let tid = threads.current().tid;
        let fronts = self
            .fronts
            .as_mut()
            .ok_or_else(|| unsupported("Win64 fronts are not installed"))?;
        fronts.set_current_tid(tid);
        match fronts
            .try_get_message_for_tid(
                tid,
                &mut self.memory,
                args[0],
                args[1],
                args[2] as u32,
                args[3] as u32,
            )
            .map_err(io::Error::other)?
        {
            Some(ret) => {
                threads.current_mut().state.regs[0] = ret;
                if via_syscall {
                    advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                } else {
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                }
                Ok(DispatchStep::Continue)
            }
            None if self.host.is_some() || threads.live_count() > 1 => {
                if via_syscall {
                    advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                } else {
                    ret_from_thunk(&self.memory, &mut threads.current_mut().state);
                }
                threads.current_mut().status = threads::ThreadStatus::WaitingMessage {
                    msg_ptr: args[0],
                    hwnd: args[1],
                    min: args[2] as u32,
                    max: args[3] as u32,
                    tid,
                };
                Ok(DispatchStep::Yield)
            }
            None => Err(io::Error::other(
                "Win64 GetMessage: blocking on the host event pump is not supported",
            )),
        }
    }

    fn dispatch_msg_wait(
        &mut self,
        threads: &mut threads::ThreadTable,
        args: &[u64; 8],
        via_syscall: bool,
    ) -> io::Result<DispatchStep> {
        const WAIT_IO_COMPLETION: u64 = 0xC0;
        const WAIT_TIMEOUT: u64 = 0x102;
        const WAIT_FAILED: u64 = 0xFFFF_FFFF;

        let finish = |memory: &GuestAddressSpace, state: &mut ScalarState, ret: u64| {
            state.regs[0] = ret;
            if via_syscall {
                advance_after_syscall(memory, state);
            } else {
                ret_from_thunk(memory, state);
            }
        };
        let count = args[0] as u32;
        let handles_ptr = args[1];
        let timeout_ms = args[2] as u32;
        let wake_mask = args[3] as u32;
        let flags = args[4] as u32;
        if count > 64 || (count != 0 && handles_ptr == 0) {
            finish(&self.memory, &mut threads.current_mut().state, WAIT_FAILED);
            return Ok(DispatchStep::Continue);
        }
        let mut handles = Vec::with_capacity(count as usize);
        for i in 0..u64::from(count) {
            let Ok(h) = read_u64(&self.memory, handles_ptr + i * 8) else {
                finish(&self.memory, &mut threads.current_mut().state, WAIT_FAILED);
                return Ok(DispatchStep::Continue);
            };
            handles.push(h);
        }
        let wait_all = flags & 1 != 0;
        let alertable = flags & 2 != 0;
        if alertable && (threads.current().alerted || !threads.current().apcs.is_empty()) {
            threads.current_mut().alerted = false;
            finish(
                &self.memory,
                &mut threads.current_mut().state,
                WAIT_IO_COMPLETION,
            );
            return Ok(DispatchStep::Continue);
        }
        let now = Instant::now();
        let deadline = if timeout_ms == u32::MAX {
            None
        } else {
            Some(now + Duration::from_millis(u64::from(timeout_ms)))
        };
        let mut pending = threads::PendingWait {
            handles,
            wait_all,
            alertable,
            deadline,
            server_poll_token: None,
            server_poll_at: None,
        };
        let cur = threads.current;
        let tid = threads.current().tid;
        if !pending.handles.is_empty() {
            if let Some(status) = self.evaluate_wait(threads, cur, &pending)? {
                finish(
                    &self.memory,
                    &mut threads.current_mut().state,
                    u64::from(status),
                );
                return Ok(DispatchStep::Continue);
            }
            if let Some((token, _)) = self.nt.server_wait_poll_state(&pending.handles) {
                pending.server_poll_token = Some(token);
                pending.server_poll_at = Some(now);
            }
        }
        if self
            .fronts
            .as_ref()
            .is_some_and(|f| f.has_pending_message_for_tid(tid, wake_mask))
        {
            finish(
                &self.memory,
                &mut threads.current_mut().state,
                u64::from(count),
            );
            return Ok(DispatchStep::Continue);
        }
        if timeout_ms == 0 {
            finish(&self.memory, &mut threads.current_mut().state, WAIT_TIMEOUT);
            return Ok(DispatchStep::Continue);
        }
        if via_syscall {
            advance_after_syscall(&self.memory, &mut threads.current_mut().state);
        } else {
            ret_from_thunk(&self.memory, &mut threads.current_mut().state);
        }
        threads.current_mut().status = threads::ThreadStatus::WaitingMsgWait {
            wait: pending,
            wake_mask,
            tid,
        };
        Ok(DispatchStep::Yield)
    }

    fn dispatch_msg_ptr_wndproc(
        &mut self,
        threads: &mut threads::ThreadTable,
        msg_ptr: u64,
    ) -> io::Result<u64> {
        if msg_ptr == 0 {
            return Ok(0);
        }
        let mut raw = [0u8; 32];
        if self.memory.read(msg_ptr, &mut raw).is_err() {
            return Ok(0);
        }
        let hwnd = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        let msg = u32::from_le_bytes(raw[8..12].try_into().unwrap());
        let wparam = u64::from_le_bytes(raw[16..24].try_into().unwrap());
        let lparam = u64::from_le_bytes(raw[24..32].try_into().unwrap());
        // WM_TIMER with a non-null TIMERPROC invokes TIMERPROC(hwnd, WM_TIMER, id, tick).
        if msg == 0x0113 && lparam != 0 {
            let tick = u64::from(self.fronts.as_ref().map_or(0, Fronts::message_tick_ms));
            return self.invoke_guest_callback(threads, lparam, [hwnd, 0x0113, wparam, tick]);
        }
        self.dispatch_wndproc_message(threads, hwnd, msg, wparam, lparam)
    }

    fn dispatch_user_message_call(
        &mut self,
        threads: &mut threads::ThreadTable,
        args: &[u64; 8],
    ) -> io::Result<u64> {
        let hwnd = args[0];
        let msg = args[1] as u32;
        let wparam = args[2];
        let lparam = args[3];
        let result_info = args[4];
        let call_type = args[5] as u32;
        match call_type {
            // NtUserDefWindowProc
            0x029e => Ok(self.fronts.as_mut().map_or(0, |f| {
                f.def_window_proc_full(&mut self.memory, hwnd, msg, wparam, lparam, args[6] == 0)
            })),
            // NtUserCallWindowProc: result_info is &win_proc_params whose +0 holds WNDPROC.
            0x02ab => {
                if result_info != 0 {
                    let func = read_u64(&self.memory, result_info).unwrap_or(0);
                    if func != 0 {
                        let _ = self.memory.write(result_info + 0x08, &hwnd.to_le_bytes());
                        let _ = self.memory.write(result_info + 0x10, &msg.to_le_bytes());
                        let _ = self.memory.write(result_info + 0x18, &wparam.to_le_bytes());
                        let _ = self.memory.write(result_info + 0x20, &lparam.to_le_bytes());
                        let _ = self.memory.write(result_info + 0x28, &0u64.to_le_bytes());
                        let _ = self.memory.write(result_info + 0x38, &func.to_le_bytes());
                        let _ = self.memory.write(result_info + 0x40, &0u64.to_le_bytes());
                        return Ok(1);
                    }
                }
                Ok(0)
            }
            // NtUserSendMessage
            0x02b1 => self.dispatch_send_message(threads, hwnd, msg, wparam, lparam, args[6] == 0),
            // NtUserSendMessageTimeout
            0x02b3 => {
                let res =
                    self.dispatch_send_message(threads, hwnd, msg, wparam, lparam, args[6] == 0)?;
                if result_info != 0
                    && self
                        .memory
                        .check(result_info + 8, 8, adv_cpu::amd64::Access::Write)
                        .is_ok()
                {
                    write_u64(&mut self.memory, result_info + 8, res)?;
                }
                Ok(1)
            }
            // NtUserSendNotifyMessage | NtUserSendMessageCallback
            0x02b7 | 0x02b8 => {
                let _ =
                    self.dispatch_send_message(threads, hwnd, msg, wparam, lparam, args[6] == 0)?;
                Ok(1)
            }
            _ => Ok(0),
        }
    }

    fn dispatch_send_message(
        &mut self,
        threads: &mut threads::ThreadTable,
        hwnd: u64,
        msg: u32,
        wparam: u64,
        lparam: u64,
        wide: bool,
    ) -> io::Result<u64> {
        if let Some(fronts) = self.fronts.as_mut() {
            fronts.note_window_message(&self.memory, hwnd, msg, wparam, lparam, wide);
        }
        let target_unicode = self
            .fronts
            .as_ref()
            .is_some_and(|f| f.is_window_unicode(hwnd));
        if !wide
            && target_unicode
            && lparam >= 0x10000
            && matches!(msg, 0x000c | 0x0143 | 0x014a | 0x0180 | 0x0181)
            && let Some(text) = message_string_cp(&self.memory, lparam, false, self.codepage)
        {
            let mut utf16: Vec<u8> = text
                .encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_le_bytes)
                .collect();
            let saved_rsp = threads.current().state.regs[RSP];
            let len = ((utf16.len() as u64) + 0x1f) & !0xf;
            let buf = saved_rsp.wrapping_sub(len + 0x40) & !0xf;
            if self.memory.write(buf, &utf16).is_ok() {
                utf16.clear();
                threads.current_mut().state.regs[RSP] = buf;
                let res = self.dispatch_wndproc_message(threads, hwnd, msg, wparam, buf);
                threads.current_mut().state.regs[RSP] = saved_rsp;
                return res;
            }
        }
        if !wide && target_unicode && msg == 0x000d && lparam >= 0x10000 && wparam > 0 {
            let max_bytes = (wparam as u32 as usize).min(4096);
            let saved_rsp = threads.current().state.regs[RSP];
            let buf_bytes = ((max_bytes * 2) as u64 + 0x1f) & !0xf;
            let buf = saved_rsp.wrapping_sub(buf_bytes + 0x40) & !0xf;
            if self.memory.write(buf, &vec![0u8; max_bytes * 2]).is_ok() {
                threads.current_mut().state.regs[RSP] = buf;
                let res = self.dispatch_wndproc_message(threads, hwnd, msg, max_bytes as u64, buf);
                threads.current_mut().state.regs[RSP] = saved_rsp;
                let _ = res?;
                let text = message_string(&self.memory, buf, true).unwrap_or_default();
                let encoded = adv_os::nls::Codec::new(self.codepage).encode(&text);
                let take = encoded.len().min(max_bytes - 1);
                let mut out = Vec::with_capacity(take + 1);
                out.extend_from_slice(&encoded[..take]);
                out.push(0);
                let _ = self.memory.write(lparam, &out);
                return Ok(take as u64);
            }
        }
        self.dispatch_wndproc_message(threads, hwnd, msg, wparam, lparam)
    }

    fn dispatch_wndproc_message(
        &mut self,
        threads: &mut threads::ThreadTable,
        hwnd: u64,
        msg: u32,
        wparam: u64,
        lparam: u64,
    ) -> io::Result<u64> {
        let trace = super::wine_fronts::input_trace_enabled()
            && matches!(
                msg,
                0x201..=0x209 | 0x0084 | 0x0021 | 0x00ff | 0x0111 | 0x00f5
            );
        let Some(proc_va) = self.fronts.as_ref().and_then(|f| f.window_proc(hwnd)) else {
            if trace {
                eprintln!(
                    "[win64-input] wndproc MISSING hwnd={hwnd:#x} msg={msg:#x} wp={wparam:#x} lp={lparam:#x}"
                );
            }
            return Ok(0);
        };
        let ret =
            self.invoke_guest_callback(threads, proc_va, [hwnd, u64::from(msg), wparam, lparam])?;
        if matches!(msg, 0x0111 | 0x00f5 | 0x00f1 | 0x000c) {
            self.dialog_dirty = true;
        }
        if trace {
            let lx = lparam as i16 as i32;
            let ly = (lparam >> 16) as i16 as i32;
            eprintln!(
                "[win64-input] wndproc hwnd={hwnd:#x} msg={msg:#x} wp={wparam:#x} lp=({lx},{ly}) proc={proc_va:#x} -> {ret:#x}"
            );
        }
        Ok(ret)
    }

    fn dispatch_create_window(
        &mut self,
        threads: &mut threads::ThreadTable,
        call: FrontCall,
        translated: &[u64; 8],
        extra: [u64; 4], // [lpCreateParams, hInstance, hMenu, hwndParent]
    ) -> io::Result<u64> {
        let tid = threads.current().tid;
        let hwnd = {
            let fronts = self
                .fronts
                .as_mut()
                .ok_or_else(|| unsupported("Win64 fronts are not installed"))?;
            fronts.set_current_tid(tid);
            match fronts.dispatch(call, &mut self.memory, translated) {
                Ok(value) => value,
                Err(error) if guest_memory_fault(&error) => 0,
                Err(error) => return Err(io::Error::other(error)),
            }
        };
        if hwnd == 0 {
            return Ok(0);
        }
        if let Some(fronts) = self.fronts.as_mut() {
            fronts.attach_window_extra(hwnd, extra[3], extra[2], extra[1]);
        }
        self.dialog_dirty = true;
        let Some(proc_va) = self.fronts.as_ref().and_then(|f| f.window_proc(hwnd)) else {
            return Ok(hwnd);
        };
        // Write 80-byte Win64 CREATESTRUCTW below the current stack pointer and lower RSP
        // across the nested callbacks so invoke_guest_callback's frame does not overlap it.
        let saved_rsp = threads.current().state.regs[RSP];
        let cs_ptr = saved_rsp.wrapping_sub(0x80) & !0xf;
        let mut cs = [0u8; 80];
        cs[0x00..0x08].copy_from_slice(&extra[0].to_le_bytes()); // lpCreateParams
        cs[0x08..0x10].copy_from_slice(&extra[1].to_le_bytes()); // hInstance
        cs[0x10..0x18].copy_from_slice(&extra[2].to_le_bytes()); // hMenu
        cs[0x18..0x20].copy_from_slice(&extra[3].to_le_bytes()); // hwndParent
        cs[0x20..0x24].copy_from_slice(&(translated[7] as i32).to_le_bytes()); // cy
        cs[0x24..0x28].copy_from_slice(&(translated[6] as i32).to_le_bytes()); // cx
        cs[0x28..0x2c].copy_from_slice(&(translated[5] as i32).to_le_bytes()); // y
        cs[0x2c..0x30].copy_from_slice(&(translated[4] as i32).to_le_bytes()); // x
        cs[0x30..0x34].copy_from_slice(&(translated[3] as i32).to_le_bytes()); // style
        cs[0x38..0x40].copy_from_slice(&translated[2].to_le_bytes()); // lpszName
        cs[0x40..0x48].copy_from_slice(&translated[1].to_le_bytes()); // lpszClass
        cs[0x48..0x4c].copy_from_slice(&(translated[0] as u32).to_le_bytes()); // dwExStyle
        if self.memory.write(cs_ptr, &cs).is_err() {
            return Ok(hwnd);
        }
        threads.current_mut().state.regs[RSP] = cs_ptr;
        let nccreate = self.invoke_guest_callback(threads, proc_va, [hwnd, 0x0081, 0, cs_ptr]);
        let nccreate = match nccreate {
            Ok(v) => v,
            Err(e) => {
                threads.current_mut().state.regs[RSP] = saved_rsp;
                return Err(e);
            }
        };
        if nccreate == 0 {
            threads.current_mut().state.regs[RSP] = saved_rsp;
            if let Some(fronts) = self.fronts.as_mut() {
                let _ = fronts.dispatch(
                    FrontCall::UserDestroyWindow,
                    &mut self.memory,
                    &[hwnd, 0, 0, 0, 0, 0, 0, 0],
                );
            }
            return Ok(0);
        }
        let create = self.invoke_guest_callback(threads, proc_va, [hwnd, 0x0001, 0, cs_ptr]);
        threads.current_mut().state.regs[RSP] = saved_rsp;
        let create = create?;
        if super::wine_fronts::input_trace_enabled() {
            eprintln!(
                "[win64-input] create_window_msgs hwnd={hwnd:#x} proc={proc_va:#x} nccreate={nccreate:#x} create={create:#x}"
            );
        }
        if create as i32 == -1 {
            if let Some(fronts) = self.fronts.as_mut() {
                let _ = fronts.dispatch(
                    FrontCall::UserDestroyWindow,
                    &mut self.memory,
                    &[hwnd, 0, 0, 0, 0, 0, 0, 0],
                );
            }
            return Ok(0);
        }
        Ok(hwnd)
    }

    fn dispatch_ds_enumerate(
        &mut self,
        threads: &mut threads::ThreadTable,
        args: &[u64; 8],
        wide: bool,
    ) -> io::Result<u64> {
        const MODULE: &str = "{0.0.0.00000000}.{2270eaf5-ed98-4c2d-ae2b-97007ff345c1}";
        let (callback, context) = (args[0], args[1]);
        if callback == 0 {
            return Ok(0x8007_0057);
        }
        let rsp = threads.current().state.regs[RSP];
        let scratch = rsp.wrapping_sub(0x200) & !0xf;
        let (guid_at, desc_at, module_at) = (scratch, scratch + 0x20, scratch + 0x80);
        let text = |text: &str| -> Vec<u8> {
            if wide {
                text.encode_utf16()
                    .chain(std::iter::once(0))
                    .flat_map(u16::to_le_bytes)
                    .collect()
            } else {
                let mut bytes = text.as_bytes().to_vec();
                bytes.push(0);
                bytes
            }
        };
        let devices: [(Option<[u8; 16]>, &str, &str); 2] = [
            (None, "Primary Sound Driver", ""),
            (Some(PLAYBACK_DEVICE_GUID), "Speakers", MODULE),
        ];
        for (guid, description, module) in devices {
            let guid_ptr = match guid {
                Some(guid) => {
                    self.memory.write(guid_at, &guid).map_err(map_error)?;
                    guid_at
                }
                None => 0,
            };
            self.memory
                .write(desc_at, &text(description))
                .map_err(map_error)?;
            self.memory
                .write(module_at, &text(module))
                .map_err(map_error)?;
            if self.invoke_guest_callback(
                threads,
                callback,
                [guid_ptr, desc_at, module_at, context],
            )? == 0
            {
                break;
            }
        }
        Ok(0)
    }

    fn dispatch_enum_display_monitors(
        &mut self,
        threads: &mut threads::ThreadTable,
    ) -> io::Result<DispatchStep> {
        let args = win64_args(&self.memory, &threads.current().state);
        let (hdc, clip_ptr, enum_proc, lparam) = (args[0], args[1], args[2], args[3]);
        if enum_proc == 0 {
            threads.current_mut().state.regs[0] = 0;
            advance_after_syscall(&self.memory, &mut threads.current_mut().state);
            return Ok(DispatchStep::Continue);
        }
        let (mut left, mut top, mut right, mut bottom) =
            (0i32, 0i32, DESKTOP.0 as i32, DESKTOP.1 as i32);
        if clip_ptr != 0 {
            let mut raw = [0u8; 16];
            if self.memory.read(clip_ptr, &mut raw).is_ok() {
                left = left.max(i32::from_le_bytes(raw[0..4].try_into().unwrap()));
                top = top.max(i32::from_le_bytes(raw[4..8].try_into().unwrap()));
                right = right.min(i32::from_le_bytes(raw[8..12].try_into().unwrap()));
                bottom = bottom.min(i32::from_le_bytes(raw[12..16].try_into().unwrap()));
            }
        }
        if left < right && top < bottom {
            let rect_va = threads.current().state.regs[RSP].wrapping_sub(0x20) & !0xf;
            let mut rect = [0u8; 16];
            rect[0..4].copy_from_slice(&left.to_le_bytes());
            rect[4..8].copy_from_slice(&top.to_le_bytes());
            rect[8..12].copy_from_slice(&right.to_le_bytes());
            rect[12..16].copy_from_slice(&bottom.to_le_bytes());
            self.memory.write(rect_va, &rect).map_err(map_error)?;
            let _ =
                self.invoke_guest_callback(threads, enum_proc, [0x10001, hdc, rect_va, lparam])?;
        }
        threads.current_mut().state.regs[0] = 1;
        advance_after_syscall(&self.memory, &mut threads.current_mut().state);
        Ok(DispatchStep::Continue)
    }

    fn dispatch_syscall(&mut self, threads: &mut threads::ThreadTable) -> io::Result<DispatchStep> {
        let rax = threads.current().state.regs[0];
        if let Some(prof) = self.profile.as_mut() {
            let service = if rax >= 0x1000 {
                WIN32K.get(rax as usize - 0x1000)
            } else {
                super::syscalls64::SYSCALLS.get(rax as usize)
            };
            let name = service.map_or("unknown", |v| v.0);
            let class = (name == "NtQuerySystemInformation")
                .then(|| threads.current().state.regs[RCX] as u32);
            *prof.win.services.entry((name, class)).or_default() += 1;
        }
        if rax >= 0x1000 {
            if let Some(&(name, _)) = WIN32K.get(rax as usize - 0x1000) {
                if name == "NtUserEnumDisplayMonitors" {
                    return self.dispatch_enum_display_monitors(threads);
                }
                if name == "NtUserGetMessage" {
                    let args = win64_args(&self.memory, &threads.current().state);
                    return self.dispatch_get_message(threads, &args, true);
                }
                if name == "NtUserMsgWaitForMultipleObjectsEx" {
                    let args = win64_args(&self.memory, &threads.current().state);
                    return self.dispatch_msg_wait(threads, &args, true);
                }
                if name == "NtUserDispatchMessage" {
                    let args = win64_args(&self.memory, &threads.current().state);
                    let value = self.dispatch_msg_ptr_wndproc(threads, args[0])?;
                    threads.current_mut().state.regs[0] = value;
                    advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                if name == "NtUserMessageCall" {
                    let args = win64_args(&self.memory, &threads.current().state);
                    let value = self.dispatch_user_message_call(threads, &args)?;
                    threads.current_mut().state.regs[0] = value;
                    advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
                if name == "NtUserCreateWindowEx" {
                    let args = win64_args(&self.memory, &threads.current().state);
                    let rsp = threads.current().state.regs[RSP];
                    let height = read_u64(&self.memory, rsp + 0x48).unwrap_or(0);
                    let parent = read_u64(&self.memory, rsp + 0x50).unwrap_or(0);
                    let menu = read_u64(&self.memory, rsp + 0x58).unwrap_or(0);
                    let instance = read_u64(&self.memory, rsp + 0x60).unwrap_or(0);
                    let params = read_u64(&self.memory, rsp + 0x68).unwrap_or(0);
                    let class_arg = if args[1] >= 0x10000 {
                        let buf = read_u64(&self.memory, args[1] + 8).unwrap_or(0);
                        if buf != 0 { buf } else { args[1] }
                    } else {
                        args[1]
                    };
                    let name_arg = if args[3] >= 0x10000 {
                        let buf = read_u64(&self.memory, args[3] + 8).unwrap_or(0);
                        if buf != 0 { buf } else { args[3] }
                    } else {
                        args[3]
                    };
                    let translated = [
                        args[0], class_arg, name_arg, args[4], args[5], args[6], args[7], height,
                    ];
                    let value = self.dispatch_create_window(
                        threads,
                        FrontCall::UserCreateWindow,
                        &translated,
                        [params, instance, menu, parent],
                    )?;
                    threads.current_mut().state.regs[0] = value;
                    advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
            }
            let tid = threads.current().tid;
            let t0 = self.profile.as_ref().map(|_| Instant::now());
            let status = self
                .win32k(tid, &threads.current().state)
                .map_err(|error| {
                    io::Error::other(format!(
                        "{error}; win32k rip={:#x}",
                        threads.current().state.rip
                    ))
                })?;
            if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                prof.record_syscall(t0.elapsed());
            }
            threads.current_mut().state.regs[0] = status;
            advance_after_syscall(&self.memory, &mut threads.current_mut().state);
            return Ok(DispatchStep::Continue);
        }
        if let Some(&(name, _)) = super::syscalls64::SYSCALLS.get(rax as usize) {
            if name == "NtClose" {
                let handle = threads.current().state.regs[RCX];
                if threads.close_handle(&mut self.memory, handle) {
                    threads.current_mut().state.regs[0] = u64::from(threads::STATUS_SUCCESS);
                    advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
            } else if name == "NtPulseEvent" {
                let handle = threads.current().state.regs[RCX];
                let prev_ptr = threads.current().state.regs[RDX];
                if self.nt.is_local_event(handle) {
                    if prev_ptr != 0
                        && self
                            .memory
                            .check(prev_ptr, 4, adv_cpu::amd64::Access::Write)
                            .is_err()
                    {
                        threads.current_mut().state.regs[0] =
                            u64::from(threads::STATUS_ACCESS_VIOLATION);
                        advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                        return Ok(DispatchStep::Continue);
                    }
                    let prev = self.nt.set_local_event_state(handle, true).unwrap_or(false);
                    self.poll_waiting_threads(threads)?;
                    self.nt.set_local_event_state(handle, false);
                    if prev_ptr != 0 {
                        write_u32(&mut self.memory, prev_ptr, u32::from(prev))?;
                    }
                    threads.current_mut().state.regs[0] = u64::from(threads::STATUS_SUCCESS);
                    advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                    return Ok(DispatchStep::Continue);
                }
            } else if matches!(name, "NtWaitForSingleObject" | "NtWaitForMultipleObjects") {
                let t0 = self.profile.as_ref().map(|_| Instant::now());
                let res = self.dispatch_wait(name, threads);
                if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                    prof.record_syscall(t0.elapsed());
                }
                return res;
            }
        }
        let t0 = self.profile.as_ref().map(|_| Instant::now());
        let mut client = threads.current_mut().client.take();
        let effect = {
            let state = &mut threads.current_mut().state;
            self.nt.syscall(&mut self.memory, state, client.as_mut())
        };
        threads.current_mut().client = client;
        if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
            prof.record_syscall(t0.elapsed());
        }
        let effect = match effect {
            Err(error) if guest_memory_fault(&error) => SyscallEffect::Status(0xc000_0005),
            Err(error) => {
                let cur = threads.current();
                return Err(io::Error::other(format!(
                    "{error}; syscall rax={} rip={:#x}",
                    cur.state.regs[0], cur.state.rip
                )));
            }
            Ok(effect) => effect,
        };
        // Both the SYSCALL instruction and the Wine thunk enter here.
        // Publish unwind data and hooks before returning to mapped code.
        self.drain_pending_pdata();
        if self.nt.mapped_images.len() != self.front_scan_count {
            self.patch_loaded_fronts()?;
        }
        match effect {
            SyscallEffect::Continue => Ok(DispatchStep::Continue),
            SyscallEffect::Yield => {
                threads.current_mut().state.regs[0] = u64::from(threads::STATUS_SUCCESS);
                advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                Ok(DispatchStep::Yield)
            }
            SyscallEffect::Sleep { until, alertable } => {
                advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                threads.current_mut().status = threads::ThreadStatus::Sleeping { until, alertable };
                Ok(DispatchStep::Yield)
            }
            SyscallEffect::ThreadOp(op) => self.dispatch_thread_op(op, threads),
            SyscallEffect::Status(status) => {
                threads.current_mut().state.regs[0] = u64::from(status);
                advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                Ok(DispatchStep::Continue)
            }
        }
    }

    fn dispatch_wait(
        &mut self,
        name: &str,
        threads: &mut threads::ThreadTable,
    ) -> io::Result<DispatchStep> {
        let args = win64_args(&self.memory, &threads.current().state);
        let now_inst = Instant::now();
        let (handles, wait_all, alertable, timeout_ptr) = if name == "NtWaitForSingleObject" {
            (vec![args[0]], false, args[1] as u8 != 0, args[2])
        } else {
            let count = args[0] as usize;
            if count == 0 || count > 64 || args[2] > 1 {
                threads.current_mut().state.regs[0] = u64::from(threads::STATUS_INVALID_PARAMETER);
                advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                return Ok(DispatchStep::Continue);
            }
            let mut list = Vec::with_capacity(count);
            for i in 0..count {
                match read_u64(&self.memory, args[1] + 8 * i as u64) {
                    Ok(h) => list.push(h),
                    Err(()) => {
                        threads.current_mut().state.regs[0] =
                            u64::from(threads::STATUS_ACCESS_VIOLATION);
                        advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                        return Ok(DispatchStep::Continue);
                    }
                }
            }
            (list, args[2] == 0, args[3] as u8 != 0, args[4])
        };
        let deadline = match threads::parse_nt_timeout(&self.memory, timeout_ptr, now_inst) {
            Ok(d) => d,
            Err(code) => {
                threads.current_mut().state.regs[0] = u64::from(code);
                advance_after_syscall(&self.memory, &mut threads.current_mut().state);
                return Ok(DispatchStep::Continue);
            }
        };
        if alertable && (threads.current().alerted || !threads.current().apcs.is_empty()) {
            threads.current_mut().alerted = false;
            threads.current_mut().state.regs[0] = u64::from(threads::STATUS_ALERTED);
            advance_after_syscall(&self.memory, &mut threads.current_mut().state);
            return Ok(DispatchStep::Continue);
        }
        let mut pending = threads::PendingWait {
            handles,
            wait_all,
            alertable,
            deadline,
            server_poll_token: None,
            server_poll_at: None,
        };
        let cur = threads.current;
        if let Some(status) = self.evaluate_wait(threads, cur, &pending)? {
            threads.current_mut().state.regs[0] = u64::from(status);
            advance_after_syscall(&self.memory, &mut threads.current_mut().state);
            return Ok(DispatchStep::Continue);
        }
        if let Some((token, _)) = self.nt.server_wait_poll_state(&pending.handles) {
            pending.server_poll_token = Some(token);
            pending.server_poll_at = Some(now_inst);
        }
        if deadline.is_some_and(|d| now_inst >= d) {
            threads.current_mut().state.regs[0] = u64::from(threads::STATUS_TIMEOUT);
            advance_after_syscall(&self.memory, &mut threads.current_mut().state);
            return Ok(DispatchStep::Continue);
        }
        advance_after_syscall(&self.memory, &mut threads.current_mut().state);
        threads.current_mut().status = threads::ThreadStatus::Waiting(pending);
        Ok(DispatchStep::Yield)
    }

    fn pump_host_bridge(&mut self) {
        let Some(host) = self.host.as_mut() else {
            return;
        };
        while let Ok(event) = host.events.try_recv() {
            match event {
                WineHostEvent::MessageBoxResult(_) => {}
                WineHostEvent::Dialog(dialog_event) => {
                    self.pending_dialog_events.push_back(dialog_event);
                    self.dialog_dirty = true;
                }
                WineHostEvent::FocusLost => {
                    if let Some(fronts) = self.fronts.as_mut() {
                        fronts.release_host_input();
                    }
                }
                WineHostEvent::Close => {
                    self.host_closed = true;
                    if let Some(fronts) = self.fronts.as_mut() {
                        fronts.post_quit_message_for_tid(0, 0);
                    }
                }
                WineHostEvent::Input {
                    message,
                    wparam,
                    lparam,
                } => {
                    if let Some(fronts) = self.fronts.as_mut() {
                        fronts.inject_host_input(message, wparam, lparam);
                    }
                }
            }
        }
        if let Some(fronts) = self.fronts.as_ref() {
            let presented = fronts.presented();
            if presented > self.last_sent_present {
                #[cfg(feature = "gpu")]
                if host.display_gpu.is_some() {
                    // Windowed GPU sessions attach both SurfaceStore (D3D9,
                    // DirectDraw, DirectShow/MF video layers) and D3D11 to this
                    // execution thread's native display GPU. Submitting an extra
                    // CPU `present_bgra` here would overwrite active video layers
                    // with the uncomposited base surface and flicker.
                    self.last_sent_present = presented;
                    return;
                }
                if fronts.presented_native() == presented {
                    self.last_sent_present = presented;
                    return;
                }
                let t0 = self.profile.as_ref().map(|_| Instant::now());
                if let Some(frame) = fronts.read_primary_bgra(&self.memory) {
                    let _ = host.frames.try_send(frame);
                    (host.wake)();
                }
                if let (Some(t0), Some(prof)) = (t0, self.profile.as_mut()) {
                    prof.record_present_copy(t0.elapsed());
                }
                self.last_sent_present = presented;
            }
        }
    }

    fn invoke_on_window_thread(
        &mut self,
        threads: &mut threads::ThreadTable,
        tid: u32,
        hwnd: u64,
        msg: u32,
        wparam: u64,
        lparam: u64,
    ) -> io::Result<u64> {
        let idx = threads
            .slots
            .iter()
            .position(|slot| {
                slot.tid == tid && !matches!(slot.status, threads::ThreadStatus::Exited(_))
            })
            .unwrap_or(threads.current);
        let saved_current = threads.current;
        let saved_status =
            std::mem::replace(&mut threads.slots[idx].status, threads::ThreadStatus::Ready);
        threads.current = idx;
        let result = self.dispatch_wndproc_message(threads, hwnd, msg, wparam, lparam);
        threads.slots[idx].status = saved_status;
        threads.current = saved_current;
        result
    }

    fn pump_dialog_bridge(&mut self, threads: &mut threads::ThreadTable) -> io::Result<()> {
        self.in_dialog_refresh = true;
        let result = self.pump_dialog_bridge_inner(threads);
        self.in_dialog_refresh = false;
        result
    }

    fn pump_dialog_bridge_inner(&mut self, threads: &mut threads::ThreadTable) -> io::Result<()> {
        while let Some(event) = self.pending_dialog_events.pop_front() {
            self.apply_dialog_event(threads, event)?;
        }
        let now = Instant::now();
        let should_refresh = self.dialog_dirty
            || self
                .last_dialog_refresh
                .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(100));
        if !should_refresh {
            return Ok(());
        }
        self.dialog_dirty = false;
        self.last_dialog_refresh = Some(now);
        let targets = self
            .fronts
            .as_ref()
            .map_or_else(Vec::new, Fronts::dialog_refresh_targets);
        for (hwnd, tid, class_name, style) in targets {
            let has_proc = self
                .fronts
                .as_ref()
                .and_then(|f| f.window_proc(hwnd))
                .is_some();
            if !has_proc {
                continue;
            }
            let mut check = None;
            let mut items = None;
            let mut selection = None;
            if class_name.eq_ignore_ascii_case("Button") && matches!(style & 0xf, 2..=6 | 9) {
                if let Ok(v) = self.invoke_on_window_thread(threads, tid, hwnd, 0x00f0, 0, 0) {
                    check = Some(v as u32 & 3);
                }
            } else if class_name.eq_ignore_ascii_case("ComboBox")
                || class_name.eq_ignore_ascii_case("ListBox")
            {
                let (m_count, m_cur, m_len, m_text) = if class_name.eq_ignore_ascii_case("ComboBox")
                {
                    (0x0146u32, 0x0147u32, 0x0149u32, 0x0148u32)
                } else {
                    (0x018bu32, 0x0188u32, 0x018au32, 0x0189u32)
                };
                if let Ok(count) = self.invoke_on_window_thread(threads, tid, hwnd, m_count, 0, 0) {
                    let count = (count as i32).clamp(0, 256) as usize;
                    let mut list = Vec::with_capacity(count);
                    let idx = threads
                        .slots
                        .iter()
                        .position(|s| {
                            s.tid == tid && !matches!(s.status, threads::ThreadStatus::Exited(_))
                        })
                        .unwrap_or(threads.current);
                    let saved_rsp = threads.slots[idx].state.regs[RSP];
                    let scratch = saved_rsp.wrapping_sub(0x480) & !0xf;
                    if self.memory.write(scratch, &[0u8; 512]).is_ok() {
                        threads.slots[idx].state.regs[RSP] = scratch;
                        for i in 0..count {
                            let len = self
                                .invoke_on_window_thread(threads, tid, hwnd, m_len, i as u64, 0)
                                .unwrap_or(0) as i32;
                            if (0..255).contains(&len) {
                                let _ = self.invoke_on_window_thread(
                                    threads, tid, hwnd, m_text, i as u64, scratch,
                                );
                                list.push(
                                    message_string(&self.memory, scratch, true).unwrap_or_default(),
                                );
                            } else {
                                list.push(String::new());
                            }
                        }
                        threads.slots[idx].state.regs[RSP] = saved_rsp;
                    }
                    items = Some(list);
                }
                if let Ok(sel) = self.invoke_on_window_thread(threads, tid, hwnd, m_cur, 0, 0) {
                    selection = Some(sel as i32);
                }
            }
            let font = self
                .invoke_on_window_thread(threads, tid, hwnd, 0x0031, 0, 0)
                .ok()
                .filter(|&f| f != 0);
            if let Some(fronts) = self.fronts.as_mut() {
                fronts.update_dialog_control_state(hwnd, check, items, selection, None, font);
            }
        }
        let Some(set) = self.fronts.as_ref().map(Fronts::build_dialog_set) else {
            return Ok(());
        };
        if set != self.last_dialog_set {
            if super::wine_fronts::input_trace_enabled() {
                eprintln!(
                    "[win64-input] dialog_set count={} blocks={} active={:#x}",
                    set.dialogs.len(),
                    set.blocks_game,
                    set.active
                );
                for d in &set.dialogs {
                    eprintln!(
                        "[win64-input]   dialog hwnd={:#x} class={:?} text={:?} client={:?} controls={}",
                        d.target.hwnd,
                        d.class,
                        d.text,
                        d.client_size,
                        d.controls.len()
                    );
                    for c in &d.controls {
                        eprintln!(
                            "[win64-input]     ctrl hwnd={:#x} id={} kind={:?} rect=({},{},{},{}) vis={} en={} chk={} text={:?}",
                            c.target.hwnd,
                            c.target.id,
                            c.kind,
                            c.rect.left,
                            c.rect.top,
                            c.rect.right,
                            c.rect.bottom,
                            c.visible,
                            c.enabled,
                            c.check,
                            c.text
                        );
                    }
                }
            }
            self.last_dialog_set = set.clone();
            if let Some(host) = self.host.as_ref()
                && let Some(tx) = host.dialog_sets.as_ref()
            {
                let _ = tx.send(set);
                (host.wake)();
            }
        }
        Ok(())
    }

    fn apply_dialog_event(
        &mut self,
        threads: &mut threads::ThreadTable,
        event: adv_device::ui::DialogEvent,
    ) -> io::Result<()> {
        use adv_device::ui::DialogEvent;
        let target = event.target();
        let Some(set) = self.fronts.as_ref().map(Fronts::build_dialog_set) else {
            return Ok(());
        };
        let Some(dialog) = set
            .dialogs
            .iter()
            .find(|d| d.target.hwnd == target.dialog && d.enabled)
        else {
            return Ok(());
        };
        let control = dialog
            .controls
            .iter()
            .find(|c| c.target == target && c.visible && c.enabled);
        let Some(fronts) = self.fronts.as_mut() else {
            return Ok(());
        };
        let Some(dlg_hwnd) = fronts.window_hwnd_from_u32(target.dialog) else {
            return Ok(());
        };
        let ctrl_hwnd = fronts.window_hwnd_from_u32(target.hwnd);
        let parent_hwnd = fronts.window_hwnd_from_u32(target.parent);
        let command = |code: u32| u64::from((target.id & 0xffff) | (code << 16));
        match (&event, control, ctrl_hwnd) {
            (DialogEvent::Close(_), _, _) if target.hwnd == target.dialog => {
                fronts.post_window_message(dlg_hwnd, 0x0010, 0, 0);
            }
            (DialogEvent::Activate(_), _, _) if target == dialog.target => {
                fronts.set_foreground_window(dlg_hwnd);
            }
            (DialogEvent::Move { x, y, .. }, _, _) if target == dialog.target => {
                let _ = fronts.set_window_pos(&mut self.memory, dlg_hwnd, *x, *y, 0, 0, 0x15);
            }
            (DialogEvent::Key { key, shift, .. }, _, _) => {
                let usable = |c: &&adv_device::ui::DialogControl| c.visible && c.enabled;
                if *key == 9 {
                    let stops: Vec<_> = dialog
                        .controls
                        .iter()
                        .filter(usable)
                        .filter(|c| c.style & 0x0001_0000 != 0)
                        .collect();
                    if !stops.is_empty() {
                        let next = stops
                            .iter()
                            .position(|c| c.target.hwnd == dialog.focus)
                            .map_or(if *shift { stops.len() - 1 } else { 0 }, |i| {
                                if *shift {
                                    (i + stops.len() - 1) % stops.len()
                                } else {
                                    (i + 1) % stops.len()
                                }
                            });
                        if let Some(h) = fronts.window_hwnd_from_u32(stops[next].target.hwnd) {
                            fronts.set_focus(h);
                        }
                    }
                } else if matches!(*key, 13 | 27) {
                    let want_id = if *key == 13 { 1 } else { 2 };
                    let buttons: Vec<_> = dialog
                        .controls
                        .iter()
                        .filter(usable)
                        .filter(|c| {
                            c.target.parent == dialog.target.hwnd
                                && c.class.eq_ignore_ascii_case("Button")
                                && c.style & 0xf <= 1
                        })
                        .collect();
                    let pick = if *key == 13 {
                        buttons
                            .iter()
                            .find(|b| b.style & 0xf == 1)
                            .or_else(|| buttons.iter().find(|b| b.target.id == want_id))
                    } else {
                        buttons.iter().find(|b| b.target.id == want_id)
                    };
                    if let Some(btn) = pick
                        && let Some(h) = fronts.window_hwnd_from_u32(btn.target.hwnd)
                    {
                        fronts.post_window_message(h, 0x00f5, 0, 0);
                    } else if *key == 27 {
                        fronts.post_window_message(dlg_hwnd, 0x0010, 0, 0);
                    }
                }
            }
            (DialogEvent::Click(_), Some(c), Some(h))
                if c.class.eq_ignore_ascii_case("Button") && c.style & 0xf != 7 =>
            {
                fronts.post_window_message(h, 0x00f5, 0, 0);
            }
            (DialogEvent::Select { index, .. }, Some(c), Some(h))
                if (0..c.items.len() as i32).contains(index) =>
            {
                let tid = fronts.window_thread(h).unwrap_or(threads.current().tid);
                let is_lb = c.class.eq_ignore_ascii_case("ListBox");
                let is_cb = c.class.eq_ignore_ascii_case("ComboBox");
                let notify = !is_lb || c.style & 1 != 0;
                if is_lb || is_cb {
                    let msg = if is_lb { 0x0186 } else { 0x014e };
                    let _ =
                        self.invoke_on_window_thread(threads, tid, h, msg, *index as u32 as u64, 0);
                    if notify && let (Some(fronts), Some(p)) = (self.fronts.as_mut(), parent_hwnd) {
                        fronts.post_window_message(p, 0x0111, command(1), h);
                    }
                }
            }
            (DialogEvent::Track { value, code, .. }, Some(c), Some(h))
                if c.class.eq_ignore_ascii_case("msctls_trackbar32") && *code <= 8 =>
            {
                let (min, max) = c.range.unwrap_or((0, 100));
                let val = (*value).clamp(min.min(max), min.max(max));
                let scroll = if c.style & 2 != 0 { 0x0115 } else { 0x0114 };
                let tid = fronts.window_thread(h).unwrap_or(threads.current().tid);
                let _ = self.invoke_on_window_thread(threads, tid, h, 0x0405, 1, val as u32 as u64);
                if let (Some(fronts), Some(p)) = (self.fronts.as_mut(), parent_hwnd) {
                    fronts.post_window_message(
                        p,
                        scroll,
                        u64::from(*code) | (u64::from(val as u32) << 16),
                        h,
                    );
                }
            }
            (DialogEvent::Text { text, .. }, Some(c), Some(h))
                if c.class.eq_ignore_ascii_case("Edit")
                    && c.style & 0x800 == 0
                    && text.len() <= 65536 =>
            {
                let tid = fronts.window_thread(h).unwrap_or(threads.current().tid);
                fronts.update_dialog_control_state(h, None, None, None, Some(text.clone()), None);
                let utf16: Vec<u8> = text
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .flat_map(u16::to_le_bytes)
                    .collect();
                let idx = threads
                    .slots
                    .iter()
                    .position(|s| {
                        s.tid == tid && !matches!(s.status, threads::ThreadStatus::Exited(_))
                    })
                    .unwrap_or(threads.current);
                let saved_rsp = threads.slots[idx].state.regs[RSP];
                let len = ((utf16.len() as u64) + 0x1f) & !0xf;
                let scratch = saved_rsp.wrapping_sub(len + 0x40) & !0xf;
                if self.memory.write(scratch, &utf16).is_ok() {
                    threads.slots[idx].state.regs[RSP] = scratch;
                    let _ = self.invoke_on_window_thread(threads, tid, h, 0x000c, 0, scratch);
                    threads.slots[idx].state.regs[RSP] = saved_rsp;
                }
                if let (Some(fronts), Some(p)) = (self.fronts.as_mut(), parent_hwnd) {
                    fronts.post_window_message(p, 0x0111, command(0x300), h);
                }
            }
            (DialogEvent::Focus(_), Some(_), Some(h)) => {
                fronts.set_focus(h);
            }
            _ => {}
        }
        Ok(())
    }

    fn patch_loaded_fronts(&mut self) -> io::Result<()> {
        // Scan immediately whenever NtMapViewOfSection records a new mapped image,
        // and stay O(1) when the mapped image count is unchanged.
        let mapped = self.nt.mapped_images.len();
        if self.front_scan_count == usize::MAX || mapped == self.front_scan_count {
            return Ok(());
        }
        self.front_scan_count = mapped;
        for name in [
            "gdi32.dll",
            "user32.dll",
            "ddraw.dll",
            "d3d9.dll",
            "dxgi.dll",
            #[cfg(feature = "gpu")]
            "d3d11.dll",
            "wined3d.dll",
            "opengl32.dll",
            "dsound.dll",
            "ole32.dll",
            "combase.dll",
            "quartz.dll",
            "mf.dll",
            "mfplat.dll",
            "ucrtbase.dll",
            "msvcrt.dll",
            "vcruntime140.dll",
        ] {
            if self.modules.contains_key(name) {
                continue;
            }
            let path = self.windows.join(name);
            if !path.is_file() {
                continue;
            }
            let bytes = fs::read(&path)?;
            let image = Pe64Image::parse(&bytes).map_err(invalid_pe)?;
            if let Some(base) = self.find_mapped_module(&image) {
                self.add_module(name, base, &image)?;
                self.hook_front_exports(name, base, &image)?;
            }
        }
        Ok(())
    }

    fn find_mapped_module(&self, image: &Pe64Image<'_>) -> Option<u64> {
        let headers = image.headers();
        let mut candidates = self.nt.mapped_images.clone();
        if !candidates.contains(&headers.image_base) {
            candidates.push(headers.image_base);
        }
        for base in candidates {
            if self.memory.page_permissions(base).is_none() {
                continue;
            }
            let mut mz = [0u8; 2];
            if self.memory.read(base, &mut mz).is_err() || mz != *b"MZ" {
                continue;
            }
            let lfanew = {
                let mut bytes = [0u8; 4];
                if self.memory.read(base + 0x3c, &mut bytes).is_err() {
                    continue;
                }
                u32::from_le_bytes(bytes) as u64
            };
            let mut stamp = [0u8; 4];
            let mut size = [0u8; 4];
            if self.memory.read(base + lfanew + 8, &mut stamp).is_err()
                || self
                    .memory
                    .read(base + lfanew + 24 + 56, &mut size)
                    .is_err()
            {
                continue;
            }
            if u32::from_le_bytes(stamp) == headers.timestamp
                && u32::from_le_bytes(size) == headers.size_of_image
            {
                return Some(base);
            }
        }
        None
    }

    fn hook_front_exports(
        &mut self,
        dll: &str,
        base: u64,
        image: &Pe64Image<'_>,
    ) -> io::Result<()> {
        for export in image.exports().map_err(invalid_pe)? {
            let Some(export_name) = export.name.as_deref() else {
                continue;
            };
            let ExportTarget::Rva(rva) = export.target else {
                continue;
            };
            let target = base + u64::from(rva);
            if dll == "mfplat.dll" && export_name == "MFCopyImage" {
                self.install_mf_copy_image_hook(target)?;
                continue;
            }
            if let Some(is_memset) = crt_bulk_export(dll, export_name) {
                self.install_crt_fast_hook(target, is_memset)?;
                continue;
            }
            let Some(call) = front_export(dll, export_name) else {
                continue;
            };
            let thunk = *self
                .front_thunks
                .get(&call)
                .ok_or_else(|| unsupported("front thunk missing"))?;
            if call == FrontCall::CoCreateInstance && self.co_create_trampoline.is_none() {
                self.co_create_trampoline = self.build_export_trampoline(target)?;
            }
            if call == FrontCall::MfCreateMediaSession && self.mf_session_trampoline.is_none() {
                self.mf_session_trampoline = self.build_export_trampoline(target)?;
                if self.mf_session_trampoline.is_none() {
                    continue;
                }
            }
            hook_export(&mut self.memory, target, thunk)?;
        }
        Ok(())
    }

    fn alloc_crt_stub_slot(&mut self) -> io::Result<u64> {
        const SLOT_STRIDE: u64 = 64;
        if let Some((next, end)) = self.crt_stub_cursor
            && next + SLOT_STRIDE <= end
        {
            self.crt_stub_cursor = Some((next + SLOT_STRIDE, end));
            return Ok(next);
        }
        let page = self.nt.next_alloc;
        self.nt.next_alloc = page.saturating_add(PAGE);
        self.memory
            .map_zeroed(
                page,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .map_err(map_error)?;
        self.crt_stub_cursor = Some((page + SLOT_STRIDE, page + PAGE));
        Ok(page)
    }

    fn install_mf_copy_image_hook(&mut self, target: u64) -> io::Result<()> {
        let Some(fallback) = self.build_export_trampoline(target)? else {
            return Ok(());
        };
        let thunk = self.thunks.alloc(Thunk::MfCopyImage { fallback })?;
        hook_export(&mut self.memory, target, thunk)
    }

    fn install_crt_fast_hook(&mut self, target: u64, is_memset: bool) -> io::Result<()> {
        let Some(fallback) = self.build_export_trampoline(target)? else {
            return Ok(());
        };
        let thunk = self.thunks.alloc(if is_memset {
            Thunk::CrtMemset { fallback }
        } else {
            Thunk::CrtMemmove { fallback }
        })?;
        // Keep small/medium calls (< 4 KiB) purely in guest JIT with zero thunk exits;
        // route large transfers to the host LowWindow bulk copy/fill path.
        const CRT_BULK_THRESHOLD: u32 = 4096;
        let mut stub = [0u8; 37];
        stub[0..3].copy_from_slice(&[0x49, 0x81, 0xf8]); // cmp r8, imm32
        stub[3..7].copy_from_slice(&CRT_BULK_THRESHOLD.to_le_bytes());
        stub[7..9].copy_from_slice(&[0x72, 0x0e]); // jb +14 (to fallback jmp)
        stub[9..15].copy_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
        stub[15..23].copy_from_slice(&thunk.to_le_bytes());
        stub[23..29].copy_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
        stub[29..37].copy_from_slice(&fallback.to_le_bytes());
        let stub_va = self.alloc_crt_stub_slot()?;
        self.memory.write(stub_va, &stub).map_err(map_error)?;
        hook_export(&mut self.memory, target, stub_va)
    }

    fn build_export_trampoline(&mut self, target: u64) -> io::Result<Option<u64>> {
        let mut orig = [0u8; 32];
        if self.memory.read(target, &mut orig).is_err() || orig[0..2] == [0xff, 0x25] {
            return Ok(None);
        }
        // Wine CRT exports frequently start with a 5-byte `jmp rel32` tail-jump
        // padded with NOP/INT3 bytes to a 16-byte boundary. Resolve the direct
        // target without allocating a separate trampoline page.
        if orig[0] == 0xe9 && orig[5..14].iter().all(|&b| b == 0x90 || b == 0xcc) {
            let rel = i32::from_le_bytes(orig[1..5].try_into().unwrap());
            return Ok(Some((target + 5).wrapping_add(rel as i64 as u64)));
        }
        let mut decoder =
            iced_x86::Decoder::with_ip(64, &orig, target, iced_x86::DecoderOptions::NONE);
        let mut insns = Vec::new();
        let mut copied = 0usize;
        let mut needs_near = false;
        while copied < 14 {
            let insn = decoder.decode();
            if insn.is_invalid() || copied + insn.len() > orig.len() {
                return Ok(None);
            }
            if insn.is_ip_rel_memory_operand() {
                needs_near = true;
            } else if !matches!(insn.flow_control(), iced_x86::FlowControl::Next) {
                return Ok(None);
            }
            let offsets = decoder.get_constant_offsets(&insn);
            insns.push((copied, insn, offsets));
            copied += insn.len();
        }
        let fits_at = |candidate: u64| {
            !needs_near
                || insns.iter().all(|(_, insn, _)| {
                    !insn.is_ip_rel_memory_operand()
                        || i32::try_from(
                            insn.ip_rel_memory_address() as i64
                                - (candidate + copied as u64) as i64,
                        )
                        .is_ok()
                })
        };
        let slot = if fits_at(self.nt.next_alloc) {
            let slot = self.nt.next_alloc;
            self.nt.next_alloc = slot.saturating_add(PAGE);
            slot
        } else {
            // Stay well outside Wine's tightly-packed DLL base range while
            // remaining within +/-2 GiB for RIP-relative displacements.
            let base = (target & !0xffff).saturating_add(0x2000_0000);
            let mut found = None;
            for step in 0..8192u64 {
                let candidate = base.saturating_add(step * 0x1_0000);
                if self.memory.page_permissions(candidate).is_none() && fits_at(candidate) {
                    found = Some(candidate);
                    break;
                }
            }
            let Some(slot) = found else {
                return Ok(None);
            };
            slot
        };
        let mut trampoline = Vec::with_capacity(copied + 14);
        for (start, insn, offsets) in insns {
            let dst_start = trampoline.len();
            trampoline.extend_from_slice(&orig[start..start + insn.len()]);
            if insn.is_ip_rel_memory_operand() {
                if !offsets.has_displacement() || offsets.displacement_size() != 4 {
                    return Ok(None);
                }
                let abs = insn.ip_rel_memory_address();
                let new_next_ip = slot + trampoline.len() as u64;
                let Ok(new_disp) = i32::try_from(abs as i64 - new_next_ip as i64) else {
                    return Ok(None);
                };
                let disp_pos = dst_start + offsets.displacement_offset();
                trampoline[disp_pos..disp_pos + 4].copy_from_slice(&new_disp.to_le_bytes());
            }
        }
        trampoline.extend_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
        trampoline.extend_from_slice(&(target + copied as u64).to_le_bytes());
        self.memory
            .map_zeroed(
                slot,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: true,
                },
            )
            .map_err(map_error)?;
        self.memory.write(slot, &trampoline).map_err(map_error)?;
        Ok(Some(slot))
    }
}

fn crt_bulk_export(dll: &str, name: &str) -> Option<bool> {
    match (dll, name) {
        ("ucrtbase.dll" | "msvcrt.dll" | "vcruntime140.dll", "memcpy" | "memmove")
        | ("ntdll.dll", "memmove" | "RtlMoveMemory" | "RtlCopyMemory") => Some(false),
        ("ucrtbase.dll" | "msvcrt.dll" | "vcruntime140.dll" | "ntdll.dll", "memset") => Some(true),
        _ => None,
    }
}

fn front_export(dll: &str, name: &str) -> Option<FrontCall> {
    Some(match (dll, name) {
        ("gdi32.dll", "CreateCompatibleDC") => FrontCall::GdiCreateCompatibleDc,
        // The native DC handles live in Fronts, outside Wine's GDI handle table.
        ("gdi32.dll", "GetDeviceCaps") => FrontCall::GdiGetDeviceCaps,
        ("gdi32.dll", "CreateDIBSection") => FrontCall::GdiCreateDibSection,
        ("gdi32.dll", "BitBlt") => FrontCall::GdiBitBlt,
        ("gdi32.dll", "PatBlt") => FrontCall::GdiPatBlt,
        ("gdi32.dll", "GetStockObject") => FrontCall::GdiGetStockObject,
        ("gdi32.dll", "GetGlyphOutlineA") => FrontCall::GdiGetGlyphOutlineA,
        ("gdi32.dll", "GetGlyphOutlineW") => FrontCall::GdiGetGlyphOutlineW,
        ("gdi32.dll", "GetTextMetricsA") => FrontCall::GdiGetTextMetricsA,
        ("gdi32.dll", "GetTextMetricsW") => FrontCall::GdiGetTextMetricsW,
        ("gdi32.dll", "TextOutW") => FrontCall::GdiTextOutW,
        ("gdi32.dll", "SetTextColor") => FrontCall::GdiSetTextColor,
        ("gdi32.dll", "SetBkColor") => FrontCall::GdiSetBkColor,
        ("gdi32.dll", "SetBkMode") => FrontCall::GdiSetBkMode,
        ("gdi32.dll", "GetTextExtentPoint32W") => FrontCall::GdiGetTextExtentPoint32W,
        ("gdi32.dll", "AddFontMemResourceEx") => FrontCall::GdiAddFontMemResourceEx,
        ("gdi32.dll", "RemoveFontMemResourceEx") => FrontCall::GdiRemoveFontMemResourceEx,
        ("gdi32.dll", "SelectObject") => FrontCall::GdiSelectObject,
        ("gdi32.dll", "DeleteObject") | ("gdi32.dll", "DeleteDC") => FrontCall::GdiDeleteObject,
        ("gdi32.dll", "CreatePatternBrush") => FrontCall::GdiCreatePatternBrush,
        ("user32.dll", "FillRect") => FrontCall::GdiFillRect,
        ("user32.dll", "RegisterClassA" | "RegisterClassExA") => FrontCall::UserRegisterClassA,
        ("user32.dll", "RegisterClassW" | "RegisterClassExW") => FrontCall::UserRegisterClass,
        ("user32.dll", "CreateWindowExA") => FrontCall::UserCreateWindowA,
        ("user32.dll", "CreateWindowExW") => FrontCall::UserCreateWindow,
        ("user32.dll", "ShowWindow") => FrontCall::UserShowWindow,
        ("user32.dll", "GetDesktopWindow") => FrontCall::UserGetDesktopWindow,
        ("user32.dll", "GetDC") => FrontCall::UserGetDc,
        ("user32.dll", "ReleaseDC") => FrontCall::UserReleaseDc,
        ("user32.dll", "BeginPaint") => FrontCall::UserBeginPaint,
        ("user32.dll", "EndPaint") => FrontCall::UserEndPaint,
        ("user32.dll", "DefWindowProcA") => FrontCall::UserDefWindowProcA,
        ("user32.dll", "DefWindowProcW") => FrontCall::UserDefWindowProc,
        ("user32.dll", "GetMessageA") | ("user32.dll", "GetMessageW") => FrontCall::UserGetMessage,
        ("user32.dll", "PeekMessageA") | ("user32.dll", "PeekMessageW") => {
            FrontCall::UserPeekMessage
        }
        ("user32.dll", "DispatchMessageA") | ("user32.dll", "DispatchMessageW") => {
            FrontCall::UserDispatchMessage
        }
        ("user32.dll", "PostMessageA") | ("user32.dll", "PostMessageW") => {
            FrontCall::UserPostMessage
        }
        ("user32.dll", "SendMessageA") => FrontCall::UserSendMessageA,
        ("user32.dll", "SendMessageW") => FrontCall::UserSendMessage,
        ("user32.dll", "CallWindowProcA") | ("user32.dll", "CallWindowProcW") => {
            FrontCall::UserCallWindowProc
        }
        ("user32.dll", "DestroyWindow") => FrontCall::UserDestroyWindow,
        ("user32.dll", "PostQuitMessage") => FrontCall::UserPostQuitMessage,
        ("user32.dll", "GetWindowRect") => FrontCall::UserGetWindowRect,
        ("user32.dll", "GetClientRect") => FrontCall::UserGetClientRect,
        ("user32.dll", "SetWindowPos") => FrontCall::UserSetWindowPos,
        ("user32.dll", "MoveWindow") => FrontCall::UserMoveWindow,
        ("user32.dll", "GetKeyState") => FrontCall::UserGetKeyState,
        ("user32.dll", "GetCursorPos") => FrontCall::UserGetCursorPos,
        ("user32.dll", "GetMessagePos") => FrontCall::UserGetMessagePos,
        ("user32.dll", "ScreenToClient") => FrontCall::UserScreenToClient,
        ("user32.dll", "ClientToScreen") => FrontCall::UserClientToScreen,
        ("user32.dll", "GetAsyncKeyState") => FrontCall::UserGetAsyncKeyState,
        ("user32.dll", "GetKeyboardState") => FrontCall::UserGetKeyboardState,
        ("user32.dll", "RegisterRawInputDevices") => FrontCall::UserRegisterRawInputDevices,
        ("user32.dll", "GetRawInputData") => FrontCall::UserGetRawInputData,
        ("user32.dll", "GetRawInputBuffer") => FrontCall::UserGetRawInputBuffer,
        ("user32.dll", "GetRawInputDeviceInfo") => FrontCall::UserGetRawInputDeviceInfo,
        ("user32.dll", "GetRawInputDeviceList") => FrontCall::UserGetRawInputDeviceList,
        ("user32.dll", "GetRegisteredRawInputDevices") => {
            FrontCall::UserGetRegisteredRawInputDevices
        }
        ("user32.dll", "MsgWaitForMultipleObjectsEx") => FrontCall::UserMsgWaitForMultipleObjectsEx,
        ("user32.dll", "MessageBoxA") | ("user32.dll", "MessageBoxExA") => {
            FrontCall::UserMessageBoxA
        }
        ("user32.dll", "MessageBoxW") | ("user32.dll", "MessageBoxExW") => {
            FrontCall::UserMessageBoxW
        }
        ("ddraw.dll", "DirectDrawCreate") | ("ddraw.dll", "DirectDrawCreateEx") => {
            FrontCall::DdCreate
        }
        #[cfg(feature = "gpu")]
        ("d3d11.dll", "D3D11CreateDevice") => FrontCall::Modern("", "D3D11CreateDevice"),
        #[cfg(feature = "gpu")]
        ("d3d11.dll", "D3D11CreateDeviceAndSwapChain") => {
            FrontCall::Modern("", "D3D11CreateDeviceAndSwapChain")
        }
        ("dxgi.dll", "CreateDXGIFactory") => FrontCall::Dxgi("CreateDXGIFactory"),
        ("dxgi.dll", "CreateDXGIFactory1") => FrontCall::Dxgi("CreateDXGIFactory1"),
        ("dxgi.dll", "CreateDXGIFactory2") => FrontCall::Dxgi("CreateDXGIFactory2"),
        ("dxgi.dll", "DXGID3D10CreateDevice") => FrontCall::Dxgi("DXGID3D10CreateDevice"),
        ("d3d9.dll", "Direct3DCreate9") => FrontCall::D3dCreate9,
        ("d3d9.dll", "Direct3DCreate9Ex") => FrontCall::D3dCreate9Ex,
        ("dsound.dll", "DirectSoundCreate") | ("dsound.dll", "DirectSoundCreate8") => {
            FrontCall::DsCreate
        }
        ("dsound.dll", "DirectSoundEnumerateA") => FrontCall::DsEnumerateA,
        ("dsound.dll", "DirectSoundEnumerateW") => FrontCall::DsEnumerateW,
        ("dsound.dll", "GetDeviceID") => FrontCall::DsGetDeviceId,
        ("winmm.dll", "waveOutGetNumDevs") => FrontCall::WaveOut("waveOutGetNumDevs"),
        ("winmm.dll", "waveOutOpen") => FrontCall::WaveOut("waveOutOpen"),
        ("winmm.dll", "waveOutClose") => FrontCall::WaveOut("waveOutClose"),
        ("winmm.dll", "waveOutPrepareHeader") => FrontCall::WaveOut("waveOutPrepareHeader"),
        ("winmm.dll", "waveOutUnprepareHeader") => FrontCall::WaveOut("waveOutUnprepareHeader"),
        ("winmm.dll", "waveOutWrite") => FrontCall::WaveOut("waveOutWrite"),
        ("winmm.dll", "waveOutPause") => FrontCall::WaveOut("waveOutPause"),
        ("winmm.dll", "waveOutRestart") => FrontCall::WaveOut("waveOutRestart"),
        ("winmm.dll", "waveOutReset") => FrontCall::WaveOut("waveOutReset"),
        ("winmm.dll", "waveOutGetPosition") => FrontCall::WaveOut("waveOutGetPosition"),
        ("winmm.dll", "waveOutGetVolume") => FrontCall::WaveOut("waveOutGetVolume"),
        ("winmm.dll", "waveOutSetVolume") => FrontCall::WaveOut("waveOutSetVolume"),
        ("winmm.dll", "waveOutGetDevCapsA") => FrontCall::WaveOut("waveOutGetDevCapsA"),
        ("winmm.dll", "waveOutGetDevCapsW") => FrontCall::WaveOut("waveOutGetDevCapsW"),
        ("winmm.dll", "waveOutGetID") => FrontCall::WaveOut("waveOutGetID"),
        ("winmm.dll", "waveOutBreakLoop") => FrontCall::WaveOut("waveOutBreakLoop"),
        ("xaudio2_8.dll", "XAudio2Create")
        | ("xaudio2_9.dll", "XAudio2Create")
        | ("xaudio2_8.dll", "XAudio2CreateWithVersionInfo")
        | ("xaudio2_9.dll", "XAudio2CreateWithVersionInfo") => FrontCall::XaCreate,
        ("mf.dll", "MFCreateVideoRenderer") => FrontCall::MfVideo("Create"),
        ("mf.dll", "MFCreateVideoRendererActivate") => FrontCall::MfRenderer(true),
        ("mf.dll", "MFCreateAudioRendererActivate") => FrontCall::MfRenderer(false),
        ("mf.dll", "MFCreateMediaSession") => FrontCall::MfCreateMediaSession,
        ("mf.dll", "MFGetService") => FrontCall::MfGetService,
        ("combase.dll", "CoCreateInstance") => FrontCall::CoCreateInstance,
        _ => return None,
    })
}

fn hook_export(memory: &mut GuestAddressSpace, target: u64, thunk: u64) -> io::Result<()> {
    let page = target & !(PAGE - 1);
    if let Some(perms) = memory.page_permissions(page) {
        let span = if memory.page_permissions(page + PAGE).is_some() {
            PAGE * 2
        } else {
            PAGE
        };
        memory
            .protect(
                page,
                span,
                Permissions {
                    read: true,
                    write: true,
                    execute: perms.execute,
                },
            )
            .map_err(map_error)?;
    }
    let mut stub = [0u8; 14];
    stub[0] = 0xff;
    stub[1] = 0x25;
    stub[6..14].copy_from_slice(&thunk.to_le_bytes());
    memory.write(target, &stub).map_err(map_error)?;
    Ok(())
}

fn map_elf(memory: &mut GuestAddressSpace, image: &ElfImage, base: u64) -> io::Result<()> {
    for segment in &image.segments {
        let address = (base + segment.virtual_address) & !(PAGE - 1);
        let end = base + segment.virtual_address + segment.memory_size;
        let size = (end.div_ceil(PAGE) * PAGE)
            .saturating_sub(address)
            .max(PAGE);
        if memory.page_permissions(address).is_none() {
            memory
                .map_zeroed(
                    address,
                    size,
                    Permissions {
                        read: true,
                        write: true,
                        execute: segment.executable,
                    },
                )
                .map_err(map_error)?;
        }
        if !segment.data.is_empty() {
            memory
                .write(base + segment.virtual_address, &segment.data)
                .map_err(map_error)?;
        }
    }
    Ok(())
}

/// Seed minimal Wine64 registry keys needed by standard Windows DLLs (such as
/// `advapi32`/`rsaenh` cryptographic providers and `shell32` known folders) when
/// booting a fresh prefix without `wineboot`.
fn seed_prefix_registry(prefix: &Path) -> io::Result<()> {
    const CRYPTO_KEYS: &str = "\n\
[Software\\\\Microsoft\\\\Cryptography\\\\Defaults\\\\Provider\\\\Microsoft Base Cryptographic Provider v1.0] 1700000000\n\
\"Image Path\"=\"rsaenh.dll\"\n\
\"Signature\"=hex:de,ad,be,ef\n\
\"Type\"=dword:00000001\n\
\n\
[Software\\\\Microsoft\\\\Cryptography\\\\Defaults\\\\Provider\\\\Microsoft Enhanced Cryptographic Provider v1.0] 1700000000\n\
\"Image Path\"=\"rsaenh.dll\"\n\
\"Signature\"=hex:de,ad,be,ef\n\
\"Type\"=dword:00000001\n\
\n\
[Software\\\\Microsoft\\\\Cryptography\\\\Defaults\\\\Provider\\\\Microsoft Strong Cryptographic Provider] 1700000000\n\
\"Image Path\"=\"rsaenh.dll\"\n\
\"Signature\"=hex:de,ad,be,ef\n\
\"Type\"=dword:00000001\n\
\n\
[Software\\\\Microsoft\\\\Cryptography\\\\Defaults\\\\Provider\\\\Microsoft RSA SChannel Cryptographic Provider] 1700000000\n\
\"Image Path\"=\"rsaenh.dll\"\n\
\"Signature\"=hex:de,ad,be,ef\n\
\"Type\"=dword:0000000c\n\
\n\
[Software\\\\Microsoft\\\\Cryptography\\\\Defaults\\\\Provider\\\\Microsoft Enhanced RSA and AES Cryptographic Provider] 1700000000\n\
\"Image Path\"=\"rsaenh.dll\"\n\
\"Signature\"=hex:de,ad,be,ef\n\
\"Type\"=dword:00000018\n\
\n\
[Software\\\\Microsoft\\\\Cryptography\\\\Defaults\\\\Provider Types\\\\Type 001] 1700000000\n\
\"Name\"=\"Microsoft Enhanced Cryptographic Provider v1.0\"\n\
\"TypeName\"=\"RSA Full (Signature and Key Exchange)\"\n\
\n\
[Software\\\\Microsoft\\\\Cryptography\\\\Defaults\\\\Provider Types\\\\Type 012] 1700000000\n\
\"Name\"=\"Microsoft RSA SChannel Cryptographic Provider\"\n\
\"TypeName\"=\"RSA SChannel\"\n\
\n\
[Software\\\\Microsoft\\\\Cryptography\\\\Defaults\\\\Provider Types\\\\Type 024] 1700000000\n\
\"Name\"=\"Microsoft Enhanced RSA and AES Cryptographic Provider\"\n\
\"TypeName\"=\"RSA Full and AES\"\n";

    const USER_SHELL_KEYS: &str = "\n\
[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Explorer\\\\User Shell Folders] 1700000000\n\
\"AppData\"=\"C:\\\\users\\\\Player\\\\AppData\\\\Roaming\"\n\
\"Local AppData\"=\"C:\\\\users\\\\Player\\\\AppData\\\\Local\"\n\
\"Personal\"=\"C:\\\\users\\\\Player\\\\Documents\"\n\
\"{A520A1A4-1780-4FF6-BD18-167343C5AF16}\"=\"C:\\\\users\\\\Player\\\\AppData\\\\LocalLow\"\n\
\n\
[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Explorer\\\\Shell Folders] 1700000000\n\
\"AppData\"=\"C:\\\\users\\\\Player\\\\AppData\\\\Roaming\"\n\
\"Local AppData\"=\"C:\\\\users\\\\Player\\\\AppData\\\\Local\"\n\
\"Personal\"=\"C:\\\\users\\\\Player\\\\Documents\"\n\
\"{A520A1A4-1780-4FF6-BD18-167343C5AF16}\"=\"C:\\\\users\\\\Player\\\\AppData\\\\LocalLow\"\n";

    let sys_path = prefix.join("system.reg");
    let sys_text = fs::read_to_string(&sys_path).unwrap_or_default();
    let mut sys_out = if sys_text.is_empty() {
        "WINE REGISTRY Version 2\n;; All keys relative to REGISTRY\\\\Machine\n\n#arch=win64\n"
            .to_string()
    } else {
        sys_text
    };
    let mut sys_changed = false;
    if !sys_out.contains("Cryptography\\\\Defaults\\\\Provider") {
        sys_out.push_str(CRYPTO_KEYS);
        sys_changed = true;
    }
    if !sys_out.contains("Windows Media Foundation\\\\ByteStreamHandlers") {
        sys_out.push_str(&media_foundation_registry_keys());
        sys_changed = true;
    }
    // Existing prefixes may already have the byte-stream handlers.
    let registry = sys_out.to_ascii_lowercase();
    for (clsid, dll) in [
        ("{e474e05a-ab65-4f6a-827c-218b1baaf31f}", "evr.dll"), // MFVideoMixer9
        ("{98455561-5136-4d28-ab08-4cee40ea2781}", "evr.dll"), // MFVideoPresenter9
        ("{fa10746c-9b63-4b6c-bc49-fc300ea5f256}", "evr.dll"), // EnhancedVideoRenderer
        ("{bcde0395-e52f-467c-8e3d-c4579291692e}", "mmdevapi.dll"), // MMDeviceEnumerator
        ("{f447b69e-1884-4a7e-8055-346f74d6edb3}", "resampledmo.dll"), // AudioResamplerMediaObject
    ] {
        let key = format!("Software\\\\Classes\\\\CLSID\\\\{clsid}\\\\InprocServer32");
        if !registry.contains(&key.to_ascii_lowercase()) {
            sys_out.push_str(&format!(
                "\n[{key}] 1700000000\n@=\"C:\\\\windows\\\\system32\\\\{dll}\"\n\"ThreadingModel\"=\"Both\"\n"
            ));
            sys_changed = true;
        }
    }
    if sys_changed {
        fs::write(&sys_path, sys_out)?;
    }

    let user_path = prefix.join("user.reg");
    let user_text = fs::read_to_string(&user_path).unwrap_or_default();
    if !user_text.contains("User Shell Folders") {
        let mut out = if user_text.is_empty() {
            "WINE REGISTRY Version 2\n;; All keys relative to REGISTRY\\\\User\\\\S-1-5-21-0-0-0-1000\n\n#arch=win64\n"
                .to_string()
        } else {
            user_text
        };
        out.push_str(USER_SHELL_KEYS);
        fs::write(&user_path, out)?;
    }
    Ok(())
}

fn media_foundation_registry_keys() -> String {
    use std::fmt::Write as _;

    const VIDEO: [u8; 16] = [
        0x76, 0x69, 0x64, 0x73, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ];
    const AUDIO: [u8; 16] = [
        0x61, 0x75, 0x64, 0x73, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ];
    const fn mf_subtype(fourcc_or_tag: u32) -> [u8; 16] {
        let b = fourcc_or_tag.to_le_bytes();
        [
            b[0], b[1], b[2], b[3], 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38,
            0x9b, 0x71,
        ]
    }
    const H264: [u8; 16] = mf_subtype(u32::from_le_bytes(*b"H264"));
    const H264_ES: [u8; 16] = [
        0xf0, 0xf4, 0x40, 0x3f, 0x22, 0x56, 0xf8, 0x4f, 0xb6, 0xd8, 0xa1, 0x7a, 0x58, 0x4b, 0xee,
        0x5e,
    ];
    const NV12: [u8; 16] = mf_subtype(u32::from_le_bytes(*b"NV12"));
    const YV12: [u8; 16] = mf_subtype(u32::from_le_bytes(*b"YV12"));
    const IYUV: [u8; 16] = mf_subtype(u32::from_le_bytes(*b"IYUV"));
    const I420: [u8; 16] = mf_subtype(u32::from_le_bytes(*b"I420"));
    const YUY2: [u8; 16] = mf_subtype(u32::from_le_bytes(*b"YUY2"));
    const RGB32: [u8; 16] = mf_subtype(0x16);
    const ARGB32: [u8; 16] = mf_subtype(0x15);
    const RGB24: [u8; 16] = mf_subtype(0x14);
    const WMV1: [u8; 16] = mf_subtype(u32::from_le_bytes(*b"WMV1"));
    const WMV2: [u8; 16] = mf_subtype(u32::from_le_bytes(*b"WMV2"));
    const WMV3: [u8; 16] = mf_subtype(u32::from_le_bytes(*b"WMV3"));
    const WVC1: [u8; 16] = mf_subtype(u32::from_le_bytes(*b"WVC1"));
    const WMVA: [u8; 16] = mf_subtype(u32::from_le_bytes(*b"WMVA"));
    const AAC: [u8; 16] = mf_subtype(0x1610);
    const ADTS: [u8; 16] = mf_subtype(0x1600);
    const RAW_AAC: [u8; 16] = mf_subtype(0x00ff);
    const PCM: [u8; 16] = mf_subtype(0x0001);
    const FLOAT: [u8; 16] = mf_subtype(0x0003);
    const MP3: [u8; 16] = mf_subtype(0x0055);
    const WMA8: [u8; 16] = mf_subtype(0x0161);
    const WMA9: [u8; 16] = mf_subtype(0x0162);
    const WMA_LOSSLESS: [u8; 16] = mf_subtype(0x0163);

    let mut out = String::with_capacity(8192);
    let clsids: &[(&str, &str)] = &[
        (
            "{317DF618-5E5A-468A-9F15-D827A9A08162}",
            "winegstreamer.dll",
        ),
        (
            "{D527607F-89CB-4E94-9571-BCFE62175613}",
            "winegstreamer.dll",
        ),
        (
            "{1F1E273D-12C0-4B3A-8E9B-1933C2498AEA}",
            "winegstreamer.dll",
        ),
        (
            "{E7889A8A-2083-4844-8370-5EE349B14503}",
            "winegstreamer.dll",
        ),
        (
            "{5B4D4E54-0620-4CF9-94AE-7823965C28B6}",
            "winegstreamer.dll",
        ),
        (
            "{62EE5DDB-4F52-48E2-8928-787B0253A0BC}",
            "winegstreamer.dll",
        ),
        (
            "{92F35E78-15A5-486B-888E-575F99651CE2}",
            "winegstreamer.dll",
        ),
        (
            "{F47E2DA5-E370-47B7-903A-078DDD45A5CC}",
            "winegstreamer.dll",
        ),
        (
            "{C9F285F8-4380-4121-971F-49A95316C27B}",
            "winegstreamer.dll",
        ),
        (
            "{5ED2E5F6-BF3E-4180-83A4-4847CC5B4EA3}",
            "winegstreamer.dll",
        ),
        (
            "{84CD8E3E-B221-434A-8882-9D6C8DF490E1}",
            "winegstreamer.dll",
        ),
        ("{48E2ED0F-98C2-4A37-BED5-166312DDD83F}", "mfreadwrite.dll"),
        ("{477EC299-1421-4BDD-971F-7CCB933F21AD}", "mf.dll"),
        ("{271C3902-6095-4C45-A22F-20091816EE9E}", "mfmp4srcsnk.dll"),
        ("{7AFA253E-F823-42F6-A5D9-714BDE467412}", "mfsrcsnk.dll"),
        ("{42C9B9F5-16FC-47EF-AF22-DA05F7C842E3}", "mfsrcsnk.dll"),
        ("{A82E50BA-8E92-41EB-9DF2-433F50EC2993}", "mfsrcsnk.dll"),
        ("{41457294-644C-4298-A28A-BD69F2C0CF3B}", "mfasfsrcsnk.dll"),
        ("{98230571-0087-4204-B020-3282538E57D3}", "colorcnv.dll"),
        ("{32D186A7-218F-4C75-8876-DD77273A8999}", "msauddecmft.dll"),
        ("{62CE7E72-4C71-4D20-B15D-452831A87D9D}", "msmpeg2vdec.dll"),
        ("{82D353DF-90BD-4382-8BC2-3F6192B76E34}", "wmvdecod.dll"),
    ];
    for &(clsid, dll) in clsids {
        let _ = writeln!(
            out,
            "\n[Software\\\\Classes\\\\CLSID\\\\{clsid}\\\\InprocServer32] 1700000000\n\
             @=\"C:\\\\windows\\\\system32\\\\{dll}\"\n\
             \"ThreadingModel\"=\"Both\""
        );
    }

    let _ = writeln!(
        out,
        "\n[Software\\\\Microsoft\\\\Windows Media Foundation\\\\SchemeHandlers\\\\file:] 1700000000\n\
         \"{{477ec299-1421-4bdd-971f-7ccb933f21ad}}\"=\"File Scheme Handler\""
    );

    const MP4_HANDLER: &str = "{271c3902-6095-4c45-a22f-20091816ee9e}";
    const ASF_HANDLER: &str = "{41457294-644c-4298-a28a-bd69f2c0cf3b}";
    const AVI_HANDLER: &str = "{7afa253e-f823-42f6-a5d9-714bde467412}";
    const WAV_HANDLER: &str = "{42c9b9f5-16fc-47ef-af22-da05f7c842e3}";
    const MP3_HANDLER: &str = "{a82e50ba-8e92-41eb-9df2-433f50ec2993}";
    let byte_stream_handlers: &[(&str, &str, &str)] = &[
        (".3g2", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        (".3gp", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        (".3gp2", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        (".3gpp", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        (".m4a", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        (".m4v", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        (".mov", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        (".mp4", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        (".mp4v", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        (".uvu", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        ("audio/3gpp", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        ("audio/3gpp2", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        ("audio/mp4", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        ("audio/MP4A-LATM", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        ("audio/x-m4a", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        ("video/3gpp", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        ("video/3gpp2", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        ("video/mp4", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        (
            "video/vnd.dece.mp4",
            MP4_HANDLER,
            "MPEG4 Byte Stream Handler",
        ),
        ("video/x-m4v", MP4_HANDLER, "MPEG4 Byte Stream Handler"),
        (".asf", ASF_HANDLER, "ASF Byte Stream Handler"),
        (".wm", ASF_HANDLER, "ASF Byte Stream Handler"),
        (".wma", ASF_HANDLER, "ASF Byte Stream Handler"),
        (".wmv", ASF_HANDLER, "ASF Byte Stream Handler"),
        ("audio/x-ms-wma", ASF_HANDLER, "ASF Byte Stream Handler"),
        ("video/x-ms-asf", ASF_HANDLER, "ASF Byte Stream Handler"),
        ("video/x-ms-wm", ASF_HANDLER, "ASF Byte Stream Handler"),
        ("video/x-ms-wmv", ASF_HANDLER, "ASF Byte Stream Handler"),
        (".avi", AVI_HANDLER, "AVI Byte Stream Handler"),
        ("video/avi", AVI_HANDLER, "AVI Byte Stream Handler"),
        ("video/msvideo", AVI_HANDLER, "AVI Byte Stream Handler"),
        ("video/x-msvideo", AVI_HANDLER, "AVI Byte Stream Handler"),
        (".wav", WAV_HANDLER, "WAV Byte Stream Handler"),
        ("audio/wav", WAV_HANDLER, "WAV Byte Stream Handler"),
        ("audio/x-wav", WAV_HANDLER, "WAV Byte Stream Handler"),
        (".mp3", MP3_HANDLER, "MP3 Byte Stream Handler"),
        ("audio/mp3", MP3_HANDLER, "MP3 Byte Stream Handler"),
        ("audio/x-mp3", MP3_HANDLER, "MP3 Byte Stream Handler"),
        ("audio/mpeg", MP3_HANDLER, "MP3 Byte Stream Handler"),
    ];
    for &(key, clsid, desc) in byte_stream_handlers {
        let _ = writeln!(
            out,
            "\n[Software\\\\Microsoft\\\\Windows Media Foundation\\\\ByteStreamHandlers\\\\{key}] 1700000000\n\
             \"{clsid}\"=\"{desc}\""
        );
    }

    let push_hex = |buf: &mut String, pairs: &[([u8; 16], [u8; 16])]| {
        let mut first = true;
        for (major, subtype) in pairs {
            for &b in major.iter().chain(subtype.iter()) {
                if !first {
                    buf.push(',');
                }
                first = false;
                let _ = write!(buf, "{b:02x}");
            }
        }
    };
    let mut register_mft = |cat: &str,
                            clsid: &str,
                            name: &str,
                            inputs: &[([u8; 16], [u8; 16])],
                            outputs: &[([u8; 16], [u8; 16])]| {
        let _ = writeln!(
            out,
            "\n[Software\\\\Classes\\\\MediaFoundation\\\\Transforms\\\\Categories\\\\{cat}\\\\{clsid}] 1700000000"
        );
        let _ = writeln!(
            out,
            "\n[Software\\\\Classes\\\\MediaFoundation\\\\Transforms\\\\{clsid}] 1700000000\n\
             @=\"{name}\"\n\
             \"MFTFlags\"=dword:00000001"
        );
        out.push_str("\"InputTypes\"=hex:");
        push_hex(&mut out, inputs);
        out.push('\n');
        out.push_str("\"OutputTypes\"=hex:");
        push_hex(&mut out, outputs);
        out.push('\n');
    };

    const CAT_VIDEO_DECODER: &str = "d6c02d4b-6833-45b4-971a-05a4b04bab91";
    const CAT_AUDIO_DECODER: &str = "9ea73fb4-ef7a-4559-8d5d-719d8f0426c7";
    const CAT_VIDEO_EFFECT: &str = "12e17c21-532c-4a6e-8a1c-40825a736397";
    const CAT_VIDEO_PROCESSOR: &str = "302ea3fc-aa5f-47f9-9f7a-c2188bb16302";
    const CAT_AUDIO_EFFECT: &str = "11064c48-3648-4ed0-932e-05ce8ac811b7";

    register_mft(
        CAT_VIDEO_DECODER,
        "62ce7e72-4c71-4d20-b15d-452831a87d9d",
        "Microsoft H264 Video Decoder MFT",
        &[(VIDEO, H264), (VIDEO, H264_ES)],
        &[(VIDEO, NV12), (VIDEO, YV12), (VIDEO, IYUV), (VIDEO, I420)],
    );
    register_mft(
        CAT_AUDIO_DECODER,
        "32d186a7-218f-4c75-8876-dd77273a8999",
        "Microsoft AAC Audio Decoder MFT",
        &[(AUDIO, AAC), (AUDIO, ADTS), (AUDIO, RAW_AAC)],
        &[(AUDIO, FLOAT), (AUDIO, PCM)],
    );
    register_mft(
        CAT_VIDEO_DECODER,
        "82d353df-90bd-4382-8bc2-3f6192b76e34",
        "WMVideo Decoder MFT",
        &[
            (VIDEO, WMV1),
            (VIDEO, WMV2),
            (VIDEO, WMV3),
            (VIDEO, WVC1),
            (VIDEO, WMVA),
        ],
        &[
            (VIDEO, NV12),
            (VIDEO, YV12),
            (VIDEO, IYUV),
            (VIDEO, I420),
            (VIDEO, YUY2),
            (VIDEO, RGB32),
            (VIDEO, RGB24),
        ],
    );
    let raw_video = [
        (VIDEO, YV12),
        (VIDEO, I420),
        (VIDEO, IYUV),
        (VIDEO, NV12),
        (VIDEO, YUY2),
        (VIDEO, RGB32),
        (VIDEO, ARGB32),
        (VIDEO, RGB24),
    ];
    register_mft(
        CAT_VIDEO_EFFECT,
        "98230571-0087-4204-b020-3282538e57d3",
        "Color Converter MFT",
        &raw_video,
        &raw_video,
    );
    register_mft(
        CAT_VIDEO_PROCESSOR,
        "d527607f-89cb-4e94-9571-bcfe62175613",
        "Video Processor MFT",
        &raw_video,
        &raw_video,
    );
    register_mft(
        CAT_AUDIO_DECODER,
        "84cd8e3e-b221-434a-8882-9d6c8df490e1",
        "MP3 Decoder MFT",
        &[(AUDIO, MP3)],
        &[(AUDIO, FLOAT), (AUDIO, PCM)],
    );
    register_mft(
        CAT_AUDIO_DECODER,
        "5b4d4e54-0620-4cf9-94ae-7823965c28b6",
        "WMA Decoder MFT",
        &[(AUDIO, WMA8), (AUDIO, WMA9), (AUDIO, WMA_LOSSLESS)],
        &[(AUDIO, FLOAT), (AUDIO, PCM)],
    );
    register_mft(
        CAT_AUDIO_EFFECT,
        "92f35e78-15a5-486b-888e-575f99651ce2",
        "Audio Resampler MFT",
        &[(AUDIO, PCM), (AUDIO, FLOAT)],
        &[(AUDIO, PCM), (AUDIO, FLOAT)],
    );

    out
}

fn populate_system32(prefix: &Path, windows: &Path) -> io::Result<()> {
    let dest = prefix.join("drive_c/windows/system32");
    for entry in fs::read_dir(windows)? {
        let entry = entry?;
        let target = dest.join(entry.file_name());
        if !target.exists() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn copy_exe(prefix: &Path, exe: &Path) -> io::Result<()> {
    let name = exe
        .file_name()
        .ok_or_else(|| unsupported("AMD64 image has no file name"))?;
    fs::copy(exe, prefix.join("drive_c").join(name))?;
    Ok(())
}

fn extract_apiset_section(bytes: &[u8]) -> Option<&[u8]> {
    let pe = Pe64Image::parse(bytes).ok()?;
    let section = pe
        .headers()
        .sections
        .iter()
        .find(|section| section.name == ".apiset")?;
    let start = section.raw_offset as usize;
    let end = start.checked_add(section.virtual_size as usize)?;
    let map = bytes.get(start..end)?;
    if map.len() < 8 {
        return None;
    }
    let version = u32::from_le_bytes(map[0..4].try_into().ok()?);
    let size = u32::from_le_bytes(map[4..8].try_into().ok()?) as usize;
    (version == 6 && size <= map.len()).then_some(map)
}

fn win64_args(memory: &GuestAddressSpace, state: &ScalarState) -> [u64; 8] {
    let mut args = [0u64; 8];
    args[0] = state.regs[RCX];
    args[1] = state.regs[RDX];
    args[2] = state.regs[R8];
    args[3] = state.regs[R9];
    for (index, slot) in args.iter_mut().enumerate().skip(4) {
        *slot = read_u64(memory, state.regs[RSP] + 0x28 + (index as u64 - 4) * 8).unwrap_or(0);
    }
    args
}

fn write_unicode_at(
    memory: &mut GuestAddressSpace,
    string: u64,
    buffer: u64,
    text: &str,
    maximum: u16,
) -> io::Result<u64> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    let bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    // Refuse to grow past the reserved MaximumLength: expanding here would
    // overwrite later RTL_USER_PROCESS_PARAMETERS UNICODE_STRING slots.
    if bytes.len() > usize::from(maximum) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Wine64 UNICODE_STRING exceeds its reserved buffer",
        ));
    }
    let mut reserved = vec![0u8; usize::from(maximum)];
    reserved[..bytes.len()].copy_from_slice(&bytes);
    memory.write(buffer, &reserved).map_err(map_error)?;
    memory
        .write(string, &(bytes.len() as u16 - 2).to_le_bytes())
        .map_err(map_error)?;
    memory
        .write(string + 2, &maximum.to_le_bytes())
        .map_err(map_error)?;
    write_u64(memory, string + 8, buffer)?;
    Ok((buffer + u64::from(maximum) + 7) & !7)
}

fn write_u32(memory: &mut GuestAddressSpace, address: u64, value: u32) -> io::Result<()> {
    memory
        .write(address, &value.to_le_bytes())
        .map_err(map_error)
}

fn write_u64(memory: &mut GuestAddressSpace, address: u64, value: u64) -> io::Result<()> {
    memory
        .write(address, &value.to_le_bytes())
        .map_err(map_error)
}

fn read_u64(memory: &GuestAddressSpace, address: u64) -> Result<u64, ()> {
    let mut bytes = [0; 8];
    memory.read(address, &mut bytes).map_err(|_| ())?;
    Ok(u64::from_le_bytes(bytes))
}

fn is_syscall(memory: &GuestAddressSpace, rip: u64) -> bool {
    let mut bytes = [0u8; 2];
    memory.read(rip, &mut bytes).is_ok() && bytes == [0x0f, 0x05]
}

fn ret_from_thunk(memory: &GuestAddressSpace, state: &mut ScalarState) {
    let ret = read_u64(memory, state.regs[RSP]).unwrap_or(0);
    state.regs[RSP] = state.regs[RSP].wrapping_add(8);
    state.rip = ret;
}

fn advance_after_syscall(memory: &GuestAddressSpace, state: &mut ScalarState) {
    if is_syscall(memory, state.rip) {
        state.rip = state.rip.wrapping_add(2);
        state.regs[RCX] = state.rip;
    } else {
        ret_from_thunk(memory, state);
    }
}

fn win32k_call_no_param(
    fronts: &mut Fronts,
    memory: &mut adv_cpu::amd64::GuestAddressSpace,
    code: u32,
) -> Result<u64, String> {
    match code {
        0 | 4 => fronts.desktop_window(memory),
        1 => Ok(0x0010_0008),
        6 => Ok(1),
        _ => Ok(0),
    }
}

fn win32k_call_one_param(
    fronts: &mut Fronts,
    memory: &mut adv_cpu::amd64::GuestAddressSpace,
    arg: u64,
    code: u32,
) -> Result<u64, String> {
    match code {
        0 => Ok(fronts.create_cursor()),
        1 | 2 | 11 | 12 => Ok(1),
        3 | 4 => Ok(0),
        5 | 10 => fronts.write_screen_rect(memory, arg),
        6 => Ok(0x00c0_c0c0),
        7 | 8 => Ok(0x200),
        9 => Ok(fronts.system_metric(arg as u32)),
        13 => fronts.kmt(memory, "OpenDisplay", arg),
        14 => {
            if arg != 0 {
                memory
                    .write(arg, fronts.keyboard_state())
                    .map_err(|error| format!("{error:?}"))?;
            }
            Ok(1)
        }
        15 => {
            if arg != 0 {
                memory
                    .write(arg, &[0u8; 256])
                    .map_err(|error| format!("{error:?}"))?;
            }
            Ok(1)
        }
        _ => Ok(0),
    }
}

fn win32k_call_two_param(
    fronts: &mut Fronts,
    memory: &mut adv_cpu::amd64::GuestAddressSpace,
    arg1: u64,
    arg2: u64,
    code: u32,
) -> Result<u64, String> {
    match code {
        // NtUserCallTwoParam_GetWinProc (0) / AllocWinProc (9)
        0 => Ok(if arg1 >= 0x10000 { arg1 } else { 1 }),
        9 => Ok(arg1),
        1 | 11 | 12 => Ok(1),
        // NtUserCallTwoParam_GetMonitorInfo
        2 => fronts.get_monitor_info(memory, arg2),
        // NtUserCallTwoParam_GetSystemMetricsForDpi
        3 => Ok(fronts.system_metric(arg1 as u32)),
        // NtUserCallTwoParam_MonitorFromRect
        4 => Ok(0x0001_0001),
        // NtUserCallTwoParam_AdjustWindowRect
        7 => fronts.adjust_window_rect(memory, arg1, arg2),
        // NtUserCallTwoParam_GetVirtualScreenRect
        8 => fronts.write_screen_rect(memory, arg1),
        _ => Ok(0),
    }
}

fn win32k_call_hwnd(fronts: &mut Fronts, hwnd: u64, code: u32) -> u64 {
    let valid = fronts.has_window(hwnd);
    match code {
        // NtUserCallHwnd_GetDialogInfo
        1 => fronts.get_dialog_info(hwnd),
        // NtUserCallHwnd_GetDpiForWindow
        2 => 96,
        // NtUserCallHwnd_GetLastActivePopup / NtUserGetFullWindowHandle
        3 | 15 => {
            if valid {
                hwnd
            } else {
                0
            }
        }
        // NtUserCallHwnd_GetParent
        5 => fronts.get_parent(hwnd),
        // NtUserCallHwnd_GetWindowDpiAwarenessContext
        6 => u64::from(fronts.process_dpi(0)),
        // IsWindow / IsCurrentProcessWindow / IsCurrentThreadWindow
        10 | 16 | 17 => u64::from(valid),
        // IsWindowEnabled
        11 => u64::from(valid && fronts.is_window_enabled(hwnd)),
        // IsWindowUnicode
        12 => u64::from(valid && fronts.is_window_unicode(hwnd)),
        // IsWindowVisible
        13 => u64::from(fronts.is_window_visible_tree(hwnd)),
        // SetForegroundWindowInternal
        14 => fronts.set_foreground_window(hwnd),
        _ => 0,
    }
}

fn win32k_call_hwnd_param(
    fronts: &mut Fronts,
    teb: u64,
    memory: &mut adv_cpu::amd64::GuestAddressSpace,
    hwnd: u64,
    param: u64,
    code: u32,
) -> Result<u64, String> {
    match code {
        // NtUserCallHwndParam_ClientToScreen
        0 => fronts.client_to_screen(memory, hwnd, param, true),
        // NtUserCallHwndParam_GetChildRect
        1 => fronts.get_child_rect(memory, hwnd, param),
        // NtUserCallHwndParam_GetWindowInfo
        8 => fronts.get_window_info(memory, hwnd, param),
        // NtUserCallHwndParam_GetWindowLongA/W / GetWindowLongPtrA/W
        9..=12 => Ok(fronts.get_window_long_ptr(hwnd, param as i32)),
        // NtUserCallHwndParam_GetWindowRect (param = &get_window_rects_params { RECT *rect; UINT dpi; })
        13 => {
            let rect_ptr = if param != 0 {
                read_u64(memory, param).unwrap_or(0)
            } else {
                0
            };
            fronts.get_window_rect(memory, hwnd, rect_ptr)
        }
        // NtUserCallHwndParam_GetClientRect / GetPresentRect (param = &get_window_rects_params)
        14 | 15 => {
            let rect_ptr = if param != 0 {
                read_u64(memory, param).unwrap_or(0)
            } else {
                0
            };
            fronts.get_client_rect(memory, hwnd, rect_ptr)
        }
        // NtUserCallHwndParam_GetWindowRelative
        16 => Ok(fronts.get_window_relative(hwnd, param as u32)),
        // NtUserCallHwndParam_GetWindowThread
        17 => {
            let Some(tid) = fronts.window_thread(hwnd) else {
                return Ok(0);
            };
            if param != 0 {
                let pid = read_u64(memory, teb + 0x40).unwrap_or(0) as u32;
                if memory.write(param, &pid.to_le_bytes()).is_err() {
                    return Ok(0);
                }
            }
            Ok(u64::from(tid))
        }
        // NtUserCallHwndParam_IsChild
        19 => Ok(u64::from(fronts.is_child(hwnd, param))),
        // NtUserCallHwndParam_MapWindowPoints (param = &map_window_points_params)
        20 => {
            if param == 0 {
                return Ok(0);
            }
            let hwnd_to = read_u64(memory, param).unwrap_or(0);
            let points = read_u64(memory, param + 8).unwrap_or(0);
            let mut count_bytes = [0u8; 4];
            let count = if memory.read(param + 16, &mut count_bytes).is_ok() {
                u32::from_le_bytes(count_bytes)
            } else {
                0
            };
            fronts.map_window_points(memory, hwnd, hwnd_to, points, count)
        }
        // NtUserCallHwndParam_MonitorFromWindow
        22 => Ok(0x0001_0001),
        // NtUserCallHwndParam_ScreenToClient
        23 => fronts.client_to_screen(memory, hwnd, param, false),
        // NtUserCallHwndParam_SetDialogInfo
        24 => Ok(fronts.set_dialog_info(hwnd, param)),
        // NtUserCallHwndParam_GetWinMonitorDpi
        28 => Ok(96),
        _ => Ok(0),
    }
}

fn enum_display_settings(
    memory: &mut GuestAddressSpace,
    index: u32,
    ptr: u64,
) -> Result<u64, String> {
    // DEVMODEW through dmDisplayFrequency. Respect the caller's dmSize.
    let mut size = [0; 2];
    if ptr == 0
        || memory.read(ptr.saturating_add(68), &mut size).is_err()
        || u16::from_le_bytes(size) < 188
    {
        return Ok(0);
    }
    let (width, height) = match index {
        0xffff_ffff | 0xffff_fffe => DESKTOP,
        _ => {
            let display = adv_dx::dxgi::display_for_size(DESKTOP);
            let Some(mode) = display.modes.get(index as usize) else {
                return Ok(0);
            };
            mode.size
        }
    };
    let mut mode = [0u8; 220];
    let len = usize::from(u16::from_le_bytes(size)).min(mode.len());
    for (chunk, unit) in mode
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(r"\\.\DISPLAY1".encode_utf16())
    {
        chunk.copy_from_slice(&unit.to_le_bytes());
    }
    mode[64..66].copy_from_slice(&0x401u16.to_le_bytes());
    mode[68..70].copy_from_slice(&(len as u16).to_le_bytes());
    for (offset, value) in [
        (72, 0x005c_0000u32),
        (168, 32),
        (172, width),
        (176, height),
        (184, 60),
    ] {
        mode[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    Ok(u64::from(memory.write(ptr, &mode[..len]).is_ok()))
}

fn win32k_enum_display_devices(
    memory: &mut adv_cpu::amd64::GuestAddressSpace,
    device_us: u64,
    index: u32,
    info_ptr: u64,
) -> Result<u64, String> {
    const STATUS_UNSUCCESSFUL: u64 = 0xc000_0001;
    if info_ptr == 0 || index != 0 {
        return Ok(STATUS_UNSUCCESSFUL);
    }
    let mut cb_bytes = [0u8; 4];
    if memory.read(info_ptr, &mut cb_bytes).is_err() {
        return Ok(STATUS_UNSUCCESSFUL);
    }
    let cb = u32::from_le_bytes(cb_bytes) as usize;
    if cb < 4 {
        return Ok(STATUS_UNSUCCESSFUL);
    }
    let querying_monitor = if device_us != 0 {
        let mut len_bytes = [0u8; 2];
        memory.read(device_us, &mut len_bytes).is_ok() && u16::from_le_bytes(len_bytes) != 0
    } else {
        false
    };
    let write_utf16_field = |mem: &mut adv_cpu::amd64::GuestAddressSpace,
                             offset: usize,
                             byte_len: usize,
                             text: &str|
     -> Result<(), String> {
        if cb < offset + byte_len {
            return Ok(());
        }
        let mut buf = vec![0u8; byte_len];
        let max_units = (byte_len / 2).saturating_sub(1);
        for (i, unit) in text.encode_utf16().take(max_units).enumerate() {
            buf[i * 2..i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
        }
        mem.write(info_ptr + offset as u64, &buf)
            .map_err(|error| format!("{error:?}"))
    };
    if querying_monitor {
        write_utf16_field(memory, 4, 64, r"\\.\DISPLAY1\Monitor0")?;
        write_utf16_field(memory, 68, 256, "Generic Non-PnP Monitor")?;
        if cb >= 328 {
            memory
                .write(info_ptr + 324, &1u32.to_le_bytes())
                .map_err(|error| format!("{error:?}"))?;
        }
        write_utf16_field(
            memory,
            328,
            256,
            r"MONITOR\Default_Monitor\{00000000-0000-0000-0000-000000000000}\0000",
        )?;
        write_utf16_field(
            memory,
            584,
            256,
            r"\Registry\Machine\System\CurrentControlSet\Control\Class\{4d36e96e-e325-11ce-bfc1-08002be10318}\0000",
        )?;
    } else {
        write_utf16_field(memory, 4, 64, r"\\.\DISPLAY1")?;
        write_utf16_field(memory, 68, 256, "Hitode Virtual Display")?;
        if cb >= 328 {
            // DISPLAY_DEVICE_ATTACHED_TO_DESKTOP | DISPLAY_DEVICE_PRIMARY_DEVICE
            memory
                .write(info_ptr + 324, &5u32.to_le_bytes())
                .map_err(|error| format!("{error:?}"))?;
        }
        write_utf16_field(memory, 328, 256, r"PCI\VEN_1234&DEV_1111")?;
        write_utf16_field(
            memory,
            584,
            256,
            r"\Registry\Machine\System\CurrentControlSet\Control\Video\{00000000-0000-0000-0000-000000000000}\0000",
        )?;
    }
    Ok(0)
}

// Wine DirectInput enumerates keyboard objects by probing set-1 scan
// codes. Unknown codes must return zero, including unused extended codes.
fn key_name_text(memory: &mut GuestAddressSpace, bits: u32, out: u64, size: i32) -> u64 {
    if out == 0 || size <= 1 {
        return 0;
    }
    let scan = (bits >> 16) & 0x1ff;
    let name = match scan {
        1..=83 => [
            "Esc",
            "1",
            "2",
            "3",
            "4",
            "5",
            "6",
            "7",
            "8",
            "9",
            "0",
            "-",
            "^",
            "Backspace",
            "Tab",
            "Q",
            "W",
            "E",
            "R",
            "T",
            "Y",
            "U",
            "I",
            "O",
            "P",
            "@",
            "[",
            "Enter",
            "Ctrl",
            "A",
            "S",
            "D",
            "F",
            "G",
            "H",
            "J",
            "K",
            "L",
            ";",
            ":",
            "Half/Full",
            "Shift",
            "]",
            "Z",
            "X",
            "C",
            "V",
            "B",
            "N",
            "M",
            ",",
            ".",
            "/",
            "Right Shift",
            "Num *",
            "Alt",
            "Space",
            "Caps Lock",
            "F1",
            "F2",
            "F3",
            "F4",
            "F5",
            "F6",
            "F7",
            "F8",
            "F9",
            "F10",
            "Num Lock",
            "Scroll Lock",
            "Num 7",
            "Num 8",
            "Num 9",
            "Num -",
            "Num 4",
            "Num 5",
            "Num 6",
            "Num +",
            "Num 1",
            "Num 2",
            "Num 3",
            "Num 0",
            "Num .",
        ][scan as usize - 1],
        0x57 => "F11",
        0x58 => "F12",
        0x70 => "Kana",
        0x73 => "Backslash",
        0x79 => "Convert",
        0x7b => "Nonconvert",
        0x7d => "Yen",
        0x11c => "Num Enter",
        0x11d => "Right Ctrl",
        0x135 => "Num /",
        0x137 => "Print Screen",
        0x138 => "Right Alt",
        0x147 => "Home",
        0x148 => "Up",
        0x149 => "Page Up",
        0x14b => "Left",
        0x14d => "Right",
        0x14f => "End",
        0x150 => "Down",
        0x151 => "Page Down",
        0x152 => "Insert",
        0x153 => "Delete",
        0x15b => "Left Windows",
        0x15c => "Right Windows",
        0x15d => "Menu",
        _ => return 0,
    };
    let name = match (bits & (1 << 25) != 0, scan) {
        (true, 0x36) => "Shift",
        (true, 0x11d) => "Ctrl",
        (true, 0x138) => "Alt",
        _ => name,
    };
    let len = name.len().min(size as usize - 1);
    let mut buf = [0; 64];
    write_utf16_fixed(&mut buf[..2 * (len + 1)], name);
    if memory.write(out, &buf[..2 * (len + 1)]).is_ok() {
        len as u64
    } else {
        0
    }
}

fn win32k_query_window(
    fronts: &Fronts,
    memory: &adv_cpu::amd64::GuestAddressSpace,
    teb: u64,
    hwnd: u64,
    cls: u32,
) -> u64 {
    if hwnd == 0 {
        return 0;
    }
    match cls {
        // WindowProcess / WindowProcess2
        0 | 1 => read_u64(memory, teb + 0x40).unwrap_or(0x20),
        // WindowThread
        2 => u64::from(
            fronts
                .window_thread(hwnd)
                .unwrap_or_else(|| read_u64(memory, teb + 0x48).unwrap_or(0x24) as u32),
        ),
        // WindowActiveWindow / WindowFocusWindow
        3 | 4 => hwnd,
        // WindowIsHung
        5 => 0,
        // WindowIsForegroundThread
        6 => 1,
        _ => 0,
    }
}

fn write_utf16_fixed(dst: &mut [u8], text: &str) {
    let max_units = (dst.len() / 2).saturating_sub(1);
    for (i, unit) in text.encode_utf16().take(max_units).enumerate() {
        dst[i * 2..i * 2 + 2].copy_from_slice(&unit.to_le_bytes());
    }
}

fn fill_text_metric_w(dst: &mut [u8], charset: u8) {
    // TEXTMETRICW (60 bytes)
    let write_i32 = |buf: &mut [u8], off: usize, v: i32| {
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    };
    write_i32(dst, 0, 16); // tmHeight
    write_i32(dst, 4, 13); // tmAscent
    write_i32(dst, 8, 3); // tmDescent
    write_i32(dst, 12, 0); // tmInternalLeading
    write_i32(dst, 16, 0); // tmExternalLeading
    write_i32(dst, 20, 8); // tmAveCharWidth
    write_i32(dst, 24, 16); // tmMaxCharWidth
    write_i32(dst, 28, 400); // tmWeight
    write_i32(dst, 32, 0); // tmOverhang
    write_i32(dst, 36, 96); // tmDigitizedAspectX
    write_i32(dst, 40, 96); // tmDigitizedAspectY
    dst[44..46].copy_from_slice(&0x0020u16.to_le_bytes()); // tmFirstChar
    dst[46..48].copy_from_slice(&0xfffdu16.to_le_bytes()); // tmLastChar
    dst[48..50].copy_from_slice(&0x003fu16.to_le_bytes()); // tmDefaultChar
    dst[50..52].copy_from_slice(&0x0020u16.to_le_bytes()); // tmBreakChar
    dst[52] = 0; // tmItalic
    dst[53] = 0; // tmUnderlined
    dst[54] = 0; // tmStruckOut
    dst[55] = 0x36; // TMPF_TRUETYPE | TMPF_VECTOR | TMPF_FIXED_PITCH | FF_MODERN
    dst[56] = charset; // tmCharSet
}

fn win32k_enum_fonts(
    memory: &mut adv_cpu::amd64::GuestAddressSpace,
    face_name_len: u32,
    face_name_ptr: u64,
    charset: u32,
    count_ptr: u64,
    buf_ptr: u64,
) -> Result<u64, String> {
    const ENTRY_SIZE: usize = 452;
    const DEFAULT_FACES: &[&str] = &[
        "ＭＳ ゴシック",
        "ＭＳ Ｐゴシック",
        "ＭＳ 明朝",
        "ＭＳ Ｐ明朝",
        "MS Gothic",
        "MS PGothic",
        "MS Mincho",
        "MS PMincho",
        "MS UI Gothic",
        "Meiryo",
        "Yu Gothic",
        "Arial",
        "Tahoma",
    ];
    if count_ptr == 0 {
        return Ok(0);
    }
    let mut capacity_bytes = [0u8; 4];
    if memory.read(count_ptr, &mut capacity_bytes).is_err() {
        return Ok(0);
    }
    let capacity = u32::from_le_bytes(capacity_bytes) as usize;
    let requested_face = if face_name_len > 0 && face_name_ptr != 0 {
        let len = (face_name_len as usize).min(31);
        let mut raw = vec![0u8; len * 2];
        if memory.read(face_name_ptr, &mut raw).is_ok() {
            let units: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| u16::from_le_bytes(c))
                .take_while(|&u| u != 0)
                .collect();
            let s = String::from_utf16_lossy(&units);
            if s.is_empty() { None } else { Some(s) }
        } else {
            None
        }
    } else {
        None
    };

    let faces: Vec<String> = if let Some(req) = requested_face {
        vec![req]
    } else {
        DEFAULT_FACES.iter().map(|s| (*s).to_string()).collect()
    };
    let needed = faces.len() * ENTRY_SIZE;
    memory
        .write(count_ptr, &(needed as u32).to_le_bytes())
        .map_err(|error| format!("{error:?}"))?;
    if buf_ptr == 0 || capacity < needed {
        return Ok(0);
    }
    // 1 = DEFAULT_CHARSET -> report SHIFTJIS_CHARSET (128)
    let cs = if charset == 1 || charset == 0 {
        128u8
    } else {
        charset as u8
    };
    let mut out = vec![0u8; needed];
    for (idx, face) in faces.iter().enumerate() {
        let e = &mut out[idx * ENTRY_SIZE..(idx + 1) * ENTRY_SIZE];
        // type = TRUETYPE_FONTTYPE (4)
        e[0..4].copy_from_slice(&4u32.to_le_bytes());
        // ENUMLOGFONTEXW at offset 4: LOGFONTW (92B)
        e[4..8].copy_from_slice(&16i32.to_le_bytes()); // lfHeight
        e[8..12].copy_from_slice(&8i32.to_le_bytes()); // lfWidth
        e[20..24].copy_from_slice(&400i32.to_le_bytes()); // lfWeight
        e[27] = cs; // lfCharSet
        e[28] = 3; // OUT_STROKE_PRECIS
        e[29] = 2; // CLIP_STROKE_PRECIS
        e[30] = 1; // DRAFT_QUALITY
        e[31] = 0x31; // FIXED_PITCH | FF_MODERN
        write_utf16_fixed(&mut e[32..96], face); // lfFaceName
        write_utf16_fixed(&mut e[96..224], face); // elfFullName
        write_utf16_fixed(&mut e[224..288], "Regular"); // elfStyle
        // Wine's EnumFontFamiliesExW passes elfScript[0] as charset to load_script_name
        e[288..290].copy_from_slice(&(u16::from(cs)).to_le_bytes());
        // NEWTEXTMETRICEXW at offset 352: TEXTMETRICW (60B) + 4 DWORDs + FONTSIGNATURE (24B)
        fill_text_metric_w(&mut e[352..412], cs);
        e[412..416].copy_from_slice(&0x0000_0040u32.to_le_bytes()); // NTM_REGULAR
        e[416..420].copy_from_slice(&2048u32.to_le_bytes()); // ntmSizeEM
        e[420..424].copy_from_slice(&2048u32.to_le_bytes()); // ntmCellHeight
        e[424..428].copy_from_slice(&1024u32.to_le_bytes()); // ntmAvgWidth
        // FONTSIGNATURE: fsUsb[0..4] (428..444), fsCsb[0..2] (444..452)
        e[428..432].copy_from_slice(&0x0000_0003u32.to_le_bytes());
        e[444..448].copy_from_slice(&0x0002_0001u32.to_le_bytes()); // Latin1 | JIS/Japan
    }
    memory
        .write(buf_ptr, &out)
        .map_err(|error| format!("{error:?}"))?;
    Ok(1)
}

fn win32k_get_outline_text_metrics(
    memory: &mut adv_cpu::amd64::GuestAddressSpace,
    cb_data: u32,
    otm_ptr: u64,
) -> Result<u64, String> {
    const TOTAL: usize = 296;
    if otm_ptr == 0 || cb_data == 0 {
        return Ok(TOTAL as u64);
    }
    let mut buf = vec![0u8; TOTAL];
    buf[0..4].copy_from_slice(&(TOTAL as u32).to_le_bytes()); // otmSize
    fill_text_metric_w(&mut buf[4..64], 128);
    buf[76..80].copy_from_slice(&0x40u32.to_le_bytes()); // otmfsSelection = REGULAR
    buf[84..88].copy_from_slice(&1i32.to_le_bytes()); // otmsCharSlopeRise
    buf[96..100].copy_from_slice(&2048u32.to_le_bytes()); // otmEMSquare
    buf[100..104].copy_from_slice(&13i32.to_le_bytes()); // otmAscent
    buf[104..108].copy_from_slice(&(-3i32).to_le_bytes()); // otmDescent
    buf[112..116].copy_from_slice(&12u32.to_le_bytes()); // otmsCapEmHeight
    buf[116..120].copy_from_slice(&8u32.to_le_bytes()); // otmsXHeight
    buf[128..132].copy_from_slice(&16i32.to_le_bytes()); // otmrcFontBox.right
    buf[132..136].copy_from_slice(&16i32.to_le_bytes()); // otmrcFontBox.bottom
    buf[136..140].copy_from_slice(&13i32.to_le_bytes()); // otmMacAscent
    buf[140..144].copy_from_slice(&(-3i32).to_le_bytes()); // otmMacDescent
    buf[148..152].copy_from_slice(&8u32.to_le_bytes()); // otmusMinimumPPEM
    // String offsets relative to struct base
    buf[200..208].copy_from_slice(&232u64.to_le_bytes()); // otmpFamilyName
    buf[208..216].copy_from_slice(&232u64.to_le_bytes()); // otmpFaceName
    buf[216..224].copy_from_slice(&264u64.to_le_bytes()); // otmpStyleName
    buf[224..232].copy_from_slice(&232u64.to_le_bytes()); // otmpFullName
    write_utf16_fixed(&mut buf[232..264], "MS Gothic");
    write_utf16_fixed(&mut buf[264..296], "Regular");
    let to_write = (cb_data as usize).min(TOTAL);
    memory
        .write(otm_ptr, &buf[..to_write])
        .map_err(|error| format!("{error:?}"))?;
    Ok(to_write as u64)
}

fn win32k_get_char_abc_widths(
    memory: &mut adv_cpu::amd64::GuestAddressSpace,
    first: u32,
    last: u32,
    chars_ptr: u64,
    flags: u32,
    buf_ptr: u64,
) -> Result<u64, String> {
    if buf_ptr == 0 {
        return Ok(0);
    }
    let is_int = (flags & 1) != 0;
    let is_indices = (flags & 2) != 0;
    let count = if is_indices || chars_ptr != 0 {
        last as usize
    } else if last >= first {
        (last - first + 1) as usize
    } else {
        return Ok(0);
    };
    if count == 0 || count > 65536 {
        return Ok(0);
    }
    let mut out = vec![0u8; count * 12];
    for i in 0..count {
        let ch = if chars_ptr != 0 {
            let mut b = [0u8; 2];
            if memory.read(chars_ptr + (i * 2) as u64, &mut b).is_ok() {
                u32::from(u16::from_le_bytes(b))
            } else {
                0x20
            }
        } else {
            first + i as u32
        };
        let width: u32 = if ch < 0x80 { 8 } else { 16 };
        let off = i * 12;
        if is_int {
            out[off..off + 4].copy_from_slice(&0i32.to_le_bytes());
            out[off + 4..off + 8].copy_from_slice(&width.to_le_bytes());
            out[off + 8..off + 12].copy_from_slice(&0i32.to_le_bytes());
        } else {
            out[off..off + 4].copy_from_slice(&0.0f32.to_le_bytes());
            out[off + 4..off + 8].copy_from_slice(&(width as f32).to_le_bytes());
            out[off + 8..off + 12].copy_from_slice(&0.0f32.to_le_bytes());
        }
    }
    memory
        .write(buf_ptr, &out)
        .map_err(|error| format!("{error:?}"))?;
    Ok(1)
}

fn win32k_system_parameters_info(
    fronts: &Fronts,
    memory: &mut adv_cpu::amd64::GuestAddressSpace,
    action: u32,
    param: u32,
    pv: u64,
) -> Result<u64, String> {
    let write_u32_out = |m: &mut GuestAddressSpace, addr: u64, v: u32| -> Result<(), String> {
        if addr != 0 {
            m.write(addr, &v.to_le_bytes())
                .map_err(|error| format!("{error:?}"))?;
        }
        Ok(())
    };
    match action {
        // SPI_GETWORKAREA
        0x30 => fronts.write_screen_rect(memory, pv),
        // SPI_GETNONCLIENTMETRICS
        0x29 => {
            if pv != 0 {
                let mut sz = [0u8; 4];
                if memory.read(pv, &mut sz).is_ok() {
                    let cb = u32::from_le_bytes(sz).max(param).min(512) as usize;
                    if cb >= 24 {
                        let mut buf = vec![0u8; cb];
                        buf[0..4].copy_from_slice(&(cb as u32).to_le_bytes());
                        // iBorderWidth = 1, iScrollWidth = 16, iScrollHeight = 16,
                        // iCaptionWidth = 18, iCaptionHeight = 20.
                        buf[4..8].copy_from_slice(&1i32.to_le_bytes());
                        buf[8..12].copy_from_slice(&16i32.to_le_bytes());
                        buf[12..16].copy_from_slice(&16i32.to_le_bytes());
                        buf[16..20].copy_from_slice(&18i32.to_le_bytes());
                        buf[20..24].copy_from_slice(&20i32.to_le_bytes());
                        memory.write(pv, &buf).map_err(|e| format!("{e:?}"))?;
                    }
                }
            }
            Ok(1)
        }
        // SPI_GETICONTITLELOGFONT
        0x1f => {
            if pv != 0 {
                let mut lf = [0u8; 92];
                lf[0..4].copy_from_slice(&(-12i32).to_le_bytes());
                lf[16..20].copy_from_slice(&400i32.to_le_bytes());
                memory.write(pv, &lf).map_err(|e| format!("{e:?}"))?;
            }
            Ok(1)
        }
        // SPI_GETWHEELSCROLLLINES / SPI_GETWHEELSCROLLCHARS
        0x68 | 0x6c => {
            write_u32_out(memory, pv, 3)?;
            Ok(1)
        }
        // SPI_GETMOUSE
        0x03 => {
            if pv != 0 {
                memory
                    .write(pv, &[0u8; 12])
                    .map_err(|error| format!("{error:?}"))?;
            }
            Ok(1)
        }
        // SPI_GETMOUSESPEED
        0x70 => {
            write_u32_out(memory, pv, 10)?;
            Ok(1)
        }
        // SPI_GETKEYBOARDSPEED
        0x0a => {
            write_u32_out(memory, pv, 31)?;
            Ok(1)
        }
        // SPI_GETKEYBOARDDELAY
        0x16 => {
            write_u32_out(memory, pv, 1)?;
            Ok(1)
        }
        // Common boolean SPI_GET* queries default to 0 (disabled).
        0x01 | 0x10 | 0x26 | 0x38 | 0x42 | 0x46 | 0x4a | 0x72 | 0x100a | 0x1022 | 0x1024
        | 0x103e | 0x1042 => {
            write_u32_out(memory, pv, 0)?;
            Ok(1)
        }
        // SPI_SET* actions acknowledge without modifying host desktop state.
        _ => Ok(1),
    }
}

fn write_icon_size(
    memory: &mut adv_cpu::amd64::GuestAddressSpace,
    width: u64,
    height: u64,
) -> Result<u64, String> {
    if width != 0 {
        memory
            .write(width, &32i32.to_le_bytes())
            .map_err(|error| format!("{error:?}"))?;
    }
    if height != 0 {
        memory
            .write(height, &32i32.to_le_bytes())
            .map_err(|error| format!("{error:?}"))?;
    }
    Ok(1)
}

fn mem_err_addr(error: adv_cpu::amd64::MemoryError) -> u64 {
    match error {
        adv_cpu::amd64::MemoryError::NonCanonical(addr)
        | adv_cpu::amd64::MemoryError::AlreadyMapped(addr)
        | adv_cpu::amd64::MemoryError::Unmapped(addr)
        | adv_cpu::amd64::MemoryError::PermissionDenied { address: addr, .. } => addr,
        _ => 0,
    }
}

fn scalar_error_to_exception(error: adv_cpu::amd64::ScalarStepError) -> Option<(u32, Vec<u64>)> {
    use adv_cpu::amd64::ScalarStepError;
    match error {
        ScalarStepError::DivideError => Some((0xc000_0094, Vec::new())),
        ScalarStepError::Fetch(e) => Some((0xc000_0005, vec![8, mem_err_addr(e)])),
        ScalarStepError::Read(e) => Some((0xc000_0005, vec![0, mem_err_addr(e)])),
        ScalarStepError::Write(e) => Some((0xc000_0005, vec![1, mem_err_addr(e)])),
        ScalarStepError::NonCanonicalTarget(addr) => Some((0xc000_0005, vec![0, addr])),
        ScalarStepError::InvalidEncoding | ScalarStepError::Incomplete => {
            Some((0xc000_001d, Vec::new()))
        }
        ScalarStepError::GeneralProtection
        | ScalarStepError::MisalignedSimd(_)
        | ScalarStepError::SimdException
        | ScalarStepError::Unsupported(_) => None,
    }
}

fn fault_address(error: adv_cpu::amd64::ScalarStepError) -> Option<u64> {
    use adv_cpu::amd64::ScalarStepError;
    let addr = match error {
        ScalarStepError::Fetch(e) | ScalarStepError::Read(e) | ScalarStepError::Write(e) => {
            mem_err_addr(e)
        }
        ScalarStepError::NonCanonicalTarget(addr) => addr,
        _ => return None,
    };
    (addr != 0).then_some(addr)
}

fn guest_memory_fault(error: &str) -> bool {
    error.contains("Unmapped")
        || error.contains("NonCanonical")
        || error.contains("AddressOverflow")
        || error.contains("PermissionDenied")
}

fn map_error(error: adv_cpu::amd64::MemoryError) -> io::Error {
    io::Error::other(format!("AMD64 memory fault: {error:?}"))
}

fn invalid_pe(error: adv_pe::PeError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

fn unsupported(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    // spec: EXEC-AMD64-60
    #[test]
    fn resolve_wine_dist_prefers_complete_win32_subtree_over_stub_root() {
        let dir =
            std::env::temp_dir().join(format!("hitode-wine-stub-root-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        // Partial root: only the PE ntdll the old single-file check required.
        let stub = dir.join("lib/wine/i386-windows/ntdll.dll");
        fs::create_dir_all(stub.parent().unwrap()).unwrap();
        fs::write(&stub, b"stub").unwrap();
        assert!(!win32_dist_ready(&dir));
        assert!(resolve_wine_dist(&dir, false).is_none());

        let win32 = dir.join("win32");
        for rel in [
            "lib/wine/i386-windows/ntdll.dll",
            "lib/wine/i386-windows/apisetschema.dll",
            "lib/wine/i386-unix/ntdll.so",
            "lib/wine/i386-unix/win32u.so",
        ] {
            let path = win32.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"fixture").unwrap();
        }
        assert!(win32_dist_ready(&win32));
        assert_eq!(
            resolve_wine_dist(&dir, false).as_deref(),
            Some(win32.as_path()),
            "complete win32/ must win over a stub root"
        );
        assert!(resolve_wine_dist(&dir, true).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn install_process_rejects_command_line_over_wchar_limit() {
        let (mut session, code_base, _, _) = m2_fixture();
        let over = "x".repeat(WINE64_COMMAND_LINE_WCHAR_LIMIT); // image path + space + this exceeds
        let launch = super::super::wine_nt::SpawnedProcess {
            arch: GuestArch::Amd64,
            host_path: None,
            exe_bytes: Vec::new(),
            exe_name: "probe.exe".into(),
            image_path: r"C:\probe.exe".into(),
            command_line: format!(r"C:\probe.exe {over}"),
            current_dir: r"C:\".into(),
            environment: None,
        };
        let err = session
            .install_process_with_params(code_base, 1, 1, &launch)
            .unwrap_err();
        assert!(
            err.to_string().contains("command line exceeds"),
            "overlong --arguments must fail clearly: {err}"
        );
        assert!(launch.command_line.encode_utf16().count() + 1 > WINE64_COMMAND_LINE_WCHAR_LIMIT);
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn existing_media_prefix_gets_renderer_and_resampler_classes_once() {
        let dir = std::env::temp_dir().join(format!("hitode-evr-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("system.reg");
        let original = media_foundation_registry_keys();
        fs::write(&path, &original).unwrap();
        seed_prefix_registry(&dir).unwrap();
        let first = fs::read_to_string(&path).unwrap();
        assert!(first.starts_with(&original));
        assert_eq!(first.matches("evr.dll").count(), 3);
        assert!(first.contains(
            r#"{f447b69e-1884-4a7e-8055-346f74d6edb3}\\InprocServer32] 1700000000
@="C:\\windows\\system32\\resampledmo.dll""#
        ));
        seed_prefix_registry(&dir).unwrap();
        assert_eq!(first, fs::read_to_string(path).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    fn wine64_dist() -> Option<PathBuf> {
        let dist = std::env::var_os("ADV_WINE64_DIST").map(PathBuf::from)?;
        if dist_ready(&dist) {
            Some(dist)
        } else {
            panic!("ADV_WINE64_DIST is set but is not a complete Wine64 distribution");
        }
    }

    fn sha256(path: &Path) -> String {
        let output = Command::new("sha256sum").arg(path).output().unwrap();
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .next()
            .unwrap()
            .to_string()
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn keyboard_names_distinguish_extended_keys_and_terminate_short_buffers() {
        let (mut session, _, dst, _) = m2_fixture();
        let memory = &mut session.memory;
        for (scan, size, expected) in [
            (0x1d, 16, "Ctrl"),
            (0x11d, 16, "Right Ctrl"),
            (0x11d, 4, "Rig"),
            (0x31d, 16, "Ctrl"),
        ] {
            let len = key_name_text(memory, scan << 16, dst, size);
            assert_eq!(len as usize, expected.len());
            assert_eq!(message_string(memory, dst, true).as_deref(), Some(expected));
        }
        assert_eq!(key_name_text(memory, 0x1ff << 16, dst, 16), 0);
        assert_eq!(key_name_text(memory, 0x1d << 16, dst, 0), 0);
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn wine64_session_starts_a_hashed_amd64_probe() {
        let Some(dist) = wine64_dist() else {
            eprintln!("skipped: ADV_WINE64_DIST is not set");
            return;
        };
        let dir = std::env::temp_dir().join("hitode-win64-wine-probe");
        let _ = fs::create_dir_all(&dir);
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/win64_wine.c");
        let exe = dir.join("win64_wine.exe");
        let status = Command::new("x86_64-w64-mingw32-gcc")
            .args(["-O2", "-s", "-o"])
            .arg(&exe)
            .arg(&source)
            .status()
            .expect("x86_64-w64-mingw32-gcc");
        assert!(status.success(), "Win64 probe compile failed");
        let digest = sha256(&exe);
        assert_eq!(digest.len(), 64);
        eprintln!("win64_wine.exe sha256 {digest}");
        let prefix = dir.join("prefix");
        let outcome = run_wine(&exe, &dist, &prefix, Duration::from_secs(180), false)
            .unwrap_or_else(|error| panic!("Wine64 session failed: {error}"));
        assert!(outcome.instructions > 0);
        assert_eq!(outcome.dist, dist);
        let written = [
            prefix.join("drive_c/wine64-probe.txt"),
            prefix.join("drive_c/windows/system32/wine64-probe.txt"),
            dir.join("wine64-probe.txt"),
        ];
        let body = written.iter().find_map(|path| fs::read(path).ok());
        assert_eq!(
            body.as_deref(),
            Some(b"ok".as_slice()),
            "hashed probe {digest} wrote {body:?}; exit {}; missing {:?}",
            outcome.exit,
            outcome.missing
        );
        // The Linux session result is not a frozen Windows exit.
        assert_eq!(outcome.exit, 0);
    }

    fn hashed_wine64_probe(
        dist: &Path,
        source_name: &str,
        exe_name: &str,
        libs: &[&str],
        marker: &str,
        expect: &[u8],
    ) {
        let dir = std::env::temp_dir().join(format!("hitode-win64-{exe_name}"));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join(source_name);
        let exe = dir.join(exe_name);
        let mut command = Command::new("x86_64-w64-mingw32-gcc");
        command.args(["-O2", "-s", "-o"]).arg(&exe).arg(&source);
        if cfg!(feature = "media") && source_name == "win64_dshow.c" {
            command.arg("-DTEST_PLAYBACK");
            fs::write(
                dir.join("sample.mpg"),
                include_bytes!("../../../adv-dx/src/dshow/graph/render/fixtures/guest_movie.mpg"),
            )
            .unwrap();
        }
        command.args(libs);
        let status = command.status().expect("x86_64-w64-mingw32-gcc");
        assert!(status.success(), "{exe_name} compile failed");
        let digest = sha256(&exe);
        assert_eq!(digest.len(), 64);
        eprintln!("{exe_name} sha256 {digest}");
        let prefix = dir.join("prefix");
        let outcome = run_wine(&exe, dist, &prefix, Duration::from_secs(180), false)
            .unwrap_or_else(|error| panic!("Wine64 session failed for {exe_name}: {error}"));
        let written = [
            prefix.join("drive_c").join(marker),
            prefix.join("drive_c/windows/system32").join(marker),
        ];
        let body = written.iter().find_map(|path| fs::read(path).ok());
        assert_eq!(
            body.as_deref(),
            Some(expect),
            "hashed probe {exe_name} {digest} wrote {body:?}; exit {}; missing {:?}",
            outcome.exit,
            outcome.missing
        );
        // The Linux session result is not a frozen Windows exit.
        assert_eq!(outcome.exit, 0);
        assert!(
            outcome.missing.is_empty(),
            "win32k or NT calls missing: {:?}",
            outcome.missing
        );
    }

    // spec: EXEC-AMD64-61 EXEC-AMD64-64 EXEC-AMD64-65
    #[test]
    fn wine64_session_draws_a_hashed_gdi_probe() {
        let Some(dist) = wine64_dist() else {
            eprintln!("skipped: ADV_WINE64_DIST is not set");
            return;
        };
        hashed_wine64_probe(
            &dist,
            "win64_gdi.c",
            "win64_gdi.exe",
            &["-lgdi32"],
            "wine64-gdi.txt",
            b"gdi",
        );
    }

    // spec: DEV-FRAME-15 EXEC-AMD64-61
    #[test]
    fn wine64_session_locks_a_hashed_directdraw_probe() {
        let Some(dist) = wine64_dist() else {
            eprintln!("skipped: ADV_WINE64_DIST is not set");
            return;
        };
        hashed_wine64_probe(
            &dist,
            "win64_ddraw.c",
            "win64_ddraw.exe",
            &["-lddraw"],
            "wine64-ddraw.txt",
            b"dd",
        );
    }

    // spec: DEV-FRAME-15 EXEC-AMD64-61
    #[test]
    fn wine64_session_presents_a_hashed_d3d9_probe() {
        let Some(dist) = wine64_dist() else {
            eprintln!("skipped: ADV_WINE64_DIST is not set");
            return;
        };
        hashed_wine64_probe(
            &dist,
            "win64_d3d9.c",
            "win64_d3d9.exe",
            &["-ld3d9"],
            "wine64-d3d9.txt",
            b"d3",
        );
    }

    // spec: DEV-FRAME-15 EXEC-AMD64-61
    #[test]
    fn wine64_session_plays_a_hashed_directsound_probe() {
        let Some(dist) = wine64_dist() else {
            eprintln!("skipped: ADV_WINE64_DIST is not set");
            return;
        };
        hashed_wine64_probe(
            &dist,
            "win64_dsound.c",
            "win64_dsound.exe",
            &["-ldsound"],
            "wine64-dsound.txt",
            b"ds",
        );
    }

    // spec: DEV-FRAME-15 EXEC-AMD64-61
    #[test]
    fn wine64_session_opens_a_hashed_directshow_probe() {
        let Some(dist) = wine64_dist() else {
            eprintln!("skipped: ADV_WINE64_DIST is not set");
            return;
        };
        hashed_wine64_probe(
            &dist,
            "win64_dshow.c",
            "win64_dshow.exe",
            &["-lole32", "-lstrmiids", "-luuid"],
            "wine64-dshow.txt",
            b"dv",
        );
    }

    // spec: DEV-FRAME-15 EXEC-AMD64-61
    #[test]
    fn wine64_session_reads_a_hashed_input_probe() {
        let Some(dist) = wine64_dist() else {
            eprintln!("skipped: ADV_WINE64_DIST is not set");
            return;
        };
        hashed_wine64_probe(
            &dist,
            "win64_input.c",
            "win64_input.exe",
            &["-luser32"],
            "wine64-input.txt",
            b"in",
        );
    }

    #[test]
    fn empty_path_is_not_a_wine64_distribution() {
        assert!(!dist_ready(Path::new(".")));
    }

    fn nt_nr(name: &str) -> u32 {
        super::super::syscalls64::SYSCALLS
            .iter()
            .position(|&(n, _)| n == name)
            .unwrap_or_else(|| panic!("missing NT syscall {name}")) as u32
    }

    fn w32k_nr(name: &str) -> u32 {
        0x1000
            + WIN32K
                .iter()
                .position(|&(n, _)| n == name)
                .unwrap_or_else(|| panic!("missing win32k syscall {name}")) as u32
    }

    fn emit_mov_imm64(code: &mut Vec<u8>, reg: u8, imm: u64) {
        let rex = 0x48 | if reg >= 8 { 1 } else { 0 };
        code.push(rex);
        code.push(0xb8 + (reg & 7));
        code.extend_from_slice(&imm.to_le_bytes());
    }

    fn emit_mov_mem_rax(code: &mut Vec<u8>, addr: u64) {
        // mov [addr], rax via movabs r11, addr; mov [r11], rax
        emit_mov_imm64(code, 11, addr);
        code.extend_from_slice(&[0x49, 0x89, 0x03]);
    }

    fn emit_load_reg_mem(code: &mut Vec<u8>, reg: u8, addr: u64) {
        // movabs r11, addr; mov reg, [r11]
        emit_mov_imm64(code, 11, addr);
        let rex = 0x49 | if reg >= 8 { 4 } else { 0 };
        code.extend_from_slice(&[rex, 0x8b, ((reg & 7) << 3) | 3]);
    }

    fn emit_syscall(code: &mut Vec<u8>, nr: u32) {
        code.push(0xb8);
        code.extend_from_slice(&nr.to_le_bytes());
        code.extend_from_slice(&[0x0f, 0x05]);
    }

    fn m2_fixture() -> (Session, u64, u64, u64) {
        let mut memory = GuestAddressSpace::new(8192);
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let rx = Permissions {
            read: true,
            write: false,
            execute: true,
        };
        let code_base = 0x40_0000;
        let data_base = 0x50_0000;
        let stack_base = 0x62_0000;
        let teb = 0x170_0000;
        let peb = 0x170_2000;
        let thunk_base = 0x180_0000;
        memory.map_zeroed(code_base, 0x4000, rw).unwrap();
        memory.map_zeroed(data_base, 0x4000, rw).unwrap();
        memory
            .map_zeroed(stack_base - 0x2_0000, 0x2_0000, rw)
            .unwrap();
        memory.map_zeroed(teb, 0x4000, rw).unwrap();
        memory.map_zeroed(thunk_base, 0x10_0000, rx).unwrap();
        memory.map_zeroed(KUSER, PAGE * 2, rw).unwrap();
        let nt = Nt::new(std::env::temp_dir(), std::env::temp_dir());
        let mut session = Session::for_unit_test(memory, nt, thunk_base, peb, teb);
        session.install_fronts().unwrap();
        (session, code_base, data_base, stack_base)
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn wine_session_jit_matches_interpreter_on_raw_syscall_and_loop() {
        fn run_case(use_jit: bool) -> (u32, u64, u64) {
            let (mut session, code_base, data_base, stack_base) = m2_fixture();
            #[cfg(all(
                target_arch = "aarch64",
                any(
                    target_os = "linux",
                    target_os = "android",
                    target_os = "macos",
                    target_os = "ios"
                )
            ))]
            if use_jit {
                session.jit = Some(jit_console::new_block_engine().unwrap());
            }
            let _ = use_jit;
            // Guest: 1000-iteration ALU loop, store accumulator, then
            // NtTerminateProcess(-1, 42) via a raw SYSCALL. This exercises the
            // JIT slice, the Fallback-to-raw-syscall arm, and exit accounting.
            let mut code = vec![0x48, 0x83, 0xec, 0x28]; // sub rsp, 0x28
            code.extend_from_slice(&[0xb9, 0xe8, 0x03, 0x00, 0x00]); // mov ecx, 1000
            code.extend_from_slice(&[0x31, 0xc0]); // xor eax, eax
            let loop_off = code.len();
            code.extend_from_slice(&[0xff, 0xc0]); // inc eax
            code.extend_from_slice(&[0xff, 0xc9]); // dec ecx
            let jne_disp = (loop_off as i64) - ((code.len() as i64) + 2);
            code.extend_from_slice(&[0x75, jne_disp as u8]); // jne loop
            // store accumulator
            emit_mov_mem_rax(&mut code, data_base + 0x08);
            // NtTerminateProcess(current process handle = u64::MAX, exit = 42)
            emit_mov_imm64(&mut code, 1, u64::MAX);
            emit_mov_imm64(&mut code, 2, 42);
            emit_syscall(&mut code, nt_nr("NtTerminateProcess"));
            // unreachable ret
            code.push(0xc3);
            session.memory.write(code_base, &code).unwrap();
            session
                .memory
                .protect(
                    code_base,
                    0x4000,
                    Permissions {
                        read: true,
                        write: false,
                        execute: true,
                    },
                )
                .unwrap();
            let exit = session.run_unit_test(code_base, stack_base).unwrap();
            let mut acc = [0u8; 8];
            session.memory.read(data_base + 0x08, &mut acc).unwrap();
            (exit, session.retired, u64::from_le_bytes(acc))
        }
        let (interp_exit, interp_retired, interp_acc) = run_case(false);
        assert_eq!(interp_exit, 42);
        assert_eq!(interp_acc, 1000);
        #[cfg(all(
            target_arch = "aarch64",
            any(
                target_os = "linux",
                target_os = "android",
                target_os = "macos",
                target_os = "ios"
            )
        ))]
        {
            let (jit_exit, jit_retired, jit_acc) = run_case(true);
            assert_eq!(jit_exit, 42);
            assert_eq!(jit_acc, 1000);
            assert_eq!(jit_retired, interp_retired);
        }
    }

    // spec: EXEC-AMD64-74
    #[test]
    fn events_dup_and_win32k_multi_object_waits_and_pulse() {
        let (mut session, code_base, data_base, stack_base) = m2_fixture();
        // Data layout:
        // +0x00: manual event handle (ev_m)
        // +0x08: auto event handle (ev_a)
        // +0x10: worker thread handle
        // +0x18: wait_all handles array [ev_m, ev_a]
        // +0x28: wait_all result
        // +0x30: pulse waiter woken marker
        // +0x38: pulse prev state
        // +0x40: query_event buffer (8 bytes)
        // +0x50: opened event handle
        // +0x58: OBJECT_ATTRIBUTES (48 bytes) + UNICODE_STRING (16 bytes) + UTF-16 "MyEv"
        // +0xb0: pulse event handle (ev_p)
        // +0xb8: worker2 thread handle
        // +0xc0: wait_any result
        let ev_m_ptr = data_base;
        let ev_a_ptr = data_base + 0x08;
        let w1_ptr = data_base + 0x10;
        let arr_ptr = data_base + 0x18;
        let wait_all_res = data_base + 0x28;
        let pulse_marker = data_base + 0x30;
        let pulse_prev = data_base + 0x38;
        let qbuf = data_base + 0x40;
        let open_ptr = data_base + 0x50;
        let oa_ptr = data_base + 0x58;
        let us_ptr = data_base + 0x88;
        let name_ptr = data_base + 0x98;
        let ev_p_ptr = data_base + 0xb0;
        let w2_ptr = data_base + 0xb8;
        let wait_any_res = data_base + 0xc0;

        let name_utf16: Vec<u8> = "MyEv".encode_utf16().flat_map(u16::to_le_bytes).collect();
        session.memory.write(name_ptr, &name_utf16).unwrap();
        session
            .memory
            .write(us_ptr, &(name_utf16.len() as u16).to_le_bytes())
            .unwrap();
        session
            .memory
            .write(us_ptr + 2, &(name_utf16.len() as u16).to_le_bytes())
            .unwrap();
        write_u64(&mut session.memory, us_ptr + 8, name_ptr).unwrap();
        write_u32(&mut session.memory, oa_ptr, 48).unwrap();
        write_u64(&mut session.memory, oa_ptr + 16, us_ptr).unwrap();

        let worker1_va = code_base + 0x800;
        let mut w1 = vec![0x48, 0x83, 0xec, 0x70]; // sub rsp, 0x70
        // WaitAll on [ev_m, ev_a]
        emit_mov_imm64(&mut w1, 1, 2);
        emit_mov_imm64(&mut w1, 2, arr_ptr);
        emit_mov_imm64(&mut w1, 8, 0); // WaitAll = 0
        emit_mov_imm64(&mut w1, 9, 0); // non-alertable
        w1.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]); // timeout = NULL
        emit_syscall(&mut w1, nt_nr("NtWaitForMultipleObjects"));
        emit_mov_mem_rax(&mut w1, wait_all_res);
        // Exit worker1
        emit_mov_imm64(&mut w1, 1, u64::MAX - 1);
        emit_mov_imm64(&mut w1, 2, 0);
        emit_syscall(&mut w1, nt_nr("NtTerminateThread"));

        let worker2_va = code_base + 0xa00;
        let mut w2 = Vec::new();
        // Wait on ev_p (will be woken by NtPulseEvent)
        emit_load_reg_mem(&mut w2, 1, ev_p_ptr);
        emit_mov_imm64(&mut w2, 2, 0);
        emit_mov_imm64(&mut w2, 8, 0);
        emit_syscall(&mut w2, nt_nr("NtWaitForSingleObject"));
        emit_mov_mem_rax(&mut w2, pulse_marker);
        emit_mov_imm64(&mut w2, 1, u64::MAX - 1);
        emit_mov_imm64(&mut w2, 2, 0);
        emit_syscall(&mut w2, nt_nr("NtTerminateThread"));

        let mut main = vec![0x48, 0x83, 0xec, 0x70]; // sub rsp, 0x70
        // Create named manual-reset event (unsignaled)
        emit_mov_imm64(&mut main, 1, ev_m_ptr);
        emit_mov_imm64(&mut main, 2, 0x1f_0003);
        emit_mov_imm64(&mut main, 8, oa_ptr);
        emit_mov_imm64(&mut main, 9, 0); // NotificationEvent (manual-reset)
        main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        emit_syscall(&mut main, nt_nr("NtCreateEvent"));
        // Open it by name
        emit_mov_imm64(&mut main, 1, open_ptr);
        emit_mov_imm64(&mut main, 2, 0x1f_0003);
        emit_mov_imm64(&mut main, 8, oa_ptr);
        emit_syscall(&mut main, nt_nr("NtOpenEvent"));
        // Create auto-reset event (unsignaled)
        emit_mov_imm64(&mut main, 1, ev_a_ptr);
        emit_mov_imm64(&mut main, 2, 0x1f_0003);
        emit_mov_imm64(&mut main, 8, 0);
        emit_mov_imm64(&mut main, 9, 1); // SynchronizationEvent (auto-reset)
        main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        emit_syscall(&mut main, nt_nr("NtCreateEvent"));
        // Create manual-reset pulse event (unsignaled)
        emit_mov_imm64(&mut main, 1, ev_p_ptr);
        emit_mov_imm64(&mut main, 2, 0x1f_0003);
        emit_mov_imm64(&mut main, 8, 0);
        emit_mov_imm64(&mut main, 9, 0);
        main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        emit_syscall(&mut main, nt_nr("NtCreateEvent"));
        // Store [ev_m, ev_a] into arr_ptr
        emit_load_reg_mem(&mut main, 0, ev_m_ptr);
        emit_mov_mem_rax(&mut main, arr_ptr);
        emit_load_reg_mem(&mut main, 0, ev_a_ptr);
        emit_mov_mem_rax(&mut main, arr_ptr + 8);
        // Spawn worker1 and worker2
        for (out, entry) in [(w1_ptr, worker1_va), (w2_ptr, worker2_va)] {
            emit_mov_imm64(&mut main, 1, out);
            emit_mov_imm64(&mut main, 2, 0x1f_ffff);
            emit_mov_imm64(&mut main, 8, 0);
            emit_mov_imm64(&mut main, 9, u64::MAX);
            emit_mov_imm64(&mut main, 10, entry);
            main.extend_from_slice(&[0x4c, 0x89, 0x54, 0x24, 0x28]); // [rsp+0x28] = entry
            for off in [0x30u8, 0x38, 0x40, 0x48, 0x50, 0x58] {
                main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, off, 0, 0, 0, 0]);
            }
            emit_syscall(&mut main, nt_nr("NtCreateThreadEx"));
        }
        // Yield so both workers enter their waits
        emit_syscall(&mut main, nt_nr("NtYieldExecution"));
        emit_syscall(&mut main, nt_nr("NtYieldExecution"));
        // Set ev_m alone (WaitAll must still stay blocked); check NtQueryEvent
        emit_load_reg_mem(&mut main, 1, ev_m_ptr);
        emit_mov_imm64(&mut main, 2, 0);
        emit_syscall(&mut main, nt_nr("NtSetEvent"));
        emit_load_reg_mem(&mut main, 1, open_ptr);
        emit_mov_imm64(&mut main, 2, 0);
        emit_mov_imm64(&mut main, 8, qbuf);
        emit_mov_imm64(&mut main, 9, 8);
        main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        emit_syscall(&mut main, nt_nr("NtQueryEvent"));
        // Pulse ev_p to wake worker2 immediately without leaving ev_p signaled
        emit_load_reg_mem(&mut main, 1, ev_p_ptr);
        emit_mov_imm64(&mut main, 2, pulse_prev);
        emit_syscall(&mut main, nt_nr("NtPulseEvent"));
        // Set ev_a so worker1's WaitAll completes (and consumes auto-reset ev_a)
        emit_load_reg_mem(&mut main, 1, ev_a_ptr);
        emit_mov_imm64(&mut main, 2, 0);
        emit_syscall(&mut main, nt_nr("NtSetEvent"));
        // WaitAny on [w1, w2] (both finish)
        emit_load_reg_mem(&mut main, 1, w1_ptr);
        emit_mov_imm64(&mut main, 2, 0);
        emit_mov_imm64(&mut main, 8, 0);
        emit_syscall(&mut main, nt_nr("NtWaitForSingleObject"));
        emit_mov_mem_rax(&mut main, wait_any_res);
        emit_load_reg_mem(&mut main, 1, w2_ptr);
        emit_mov_imm64(&mut main, 2, 0);
        emit_mov_imm64(&mut main, 8, 0);
        emit_syscall(&mut main, nt_nr("NtWaitForSingleObject"));
        // Reset ev_m via NtClearEvent, verify ev_a was auto-reset
        emit_load_reg_mem(&mut main, 1, ev_m_ptr);
        emit_syscall(&mut main, nt_nr("NtClearEvent"));
        // Exit with 77
        emit_mov_imm64(&mut main, 1, u64::MAX);
        emit_mov_imm64(&mut main, 2, 77);
        emit_syscall(&mut main, nt_nr("NtTerminateProcess"));

        session.memory.write(code_base, &main).unwrap();
        session.memory.write(worker1_va, &w1).unwrap();
        session.memory.write(worker2_va, &w2).unwrap();
        session
            .memory
            .protect(
                code_base,
                0x4000,
                Permissions {
                    read: true,
                    write: false,
                    execute: true,
                },
            )
            .unwrap();

        let exit = session.run_unit_test(code_base, stack_base).unwrap();
        assert_eq!(exit, 77);
        assert_eq!(read_u64(&session.memory, wait_all_res).unwrap(), 0);
        assert_eq!(read_u64(&session.memory, pulse_marker).unwrap(), 0);
        assert_eq!(read_u64(&session.memory, wait_any_res).unwrap(), 0);
        let mut q = [0u8; 8];
        session.memory.read(qbuf, &mut q).unwrap();
        assert_eq!(u32::from_le_bytes(q[0..4].try_into().unwrap()), 0); // manual-reset
        assert_eq!(u32::from_le_bytes(q[4..8].try_into().unwrap()), 1); // signaled before clear
        let ev_m = read_u64(&session.memory, ev_m_ptr).unwrap();
        let ev_a = read_u64(&session.memory, ev_a_ptr).unwrap();
        let ev_p = read_u64(&session.memory, ev_p_ptr).unwrap();
        assert_eq!(session.nt.local_event_signaled(ev_m), Some(false));
        assert_eq!(session.nt.local_event_signaled(ev_a), Some(false));
        assert_eq!(session.nt.local_event_signaled(ev_p), Some(false));
    }

    // spec: EXEC-AMD64-74
    #[test]
    fn events_dup_and_win32k_duplicate_object_and_bootstrap_provenance() {
        let (mut session, code_base, data_base, stack_base) = m2_fixture();
        // Bootstrap image provenance check.
        let dir = std::env::temp_dir().join(format!("hitode-m2-prov-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let img_a = dir.join("a.dll");
        let img_alias = dir.join("alias.dll");
        let img_b = dir.join("b.dll");
        fs::write(&img_a, b"MZ-a").unwrap();
        fs::hard_link(&img_a, &img_alias).unwrap();
        fs::write(&img_b, b"MZ-b").unwrap();
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        session.memory.map_zeroed(0x100_0000, PAGE, rw).unwrap();
        session.memory.map_zeroed(0x101_0000, PAGE, rw).unwrap();
        session.memory.map_zeroed(0x102_0000, PAGE, rw).unwrap();
        session
            .nt
            .record_bootstrap_image(0x100_0000, PAGE, &fs::File::open(&img_a).unwrap());
        session
            .nt
            .record_bootstrap_image(0x101_0000, PAGE, &fs::File::open(&img_alias).unwrap());
        session
            .nt
            .record_bootstrap_image(0x102_0000, PAGE, &fs::File::open(&img_b).unwrap());
        let mut st = ScalarState::new(0);
        st.regs[0] = u64::from(nt_nr("NtAreMappedFilesTheSame"));
        st.regs[RCX] = 0x100_0000;
        st.regs[RDX] = 0x101_0000;
        assert!(matches!(
            session
                .nt
                .syscall(&mut session.memory, &mut st, None)
                .unwrap(),
            SyscallEffect::Status(0)
        ));
        st.regs[RDX] = 0x102_0000;
        assert!(matches!(
            session
                .nt
                .syscall(&mut session.memory, &mut st, None)
                .unwrap(),
            SyscallEffect::Status(0xc000_00d4)
        ));
        let _ = fs::remove_dir_all(&dir);

        // NtDuplicateObject on local event (with DUPLICATE_CLOSE_SOURCE) and thread pseudo-handle.
        let ev_ptr = data_base;
        let dup_ev_ptr = data_base + 8;
        let dup_th_ptr = data_base + 16;
        let mut code = vec![0x48, 0x83, 0xec, 0x70]; // sub rsp, 0x70
        // Create event
        emit_mov_imm64(&mut code, 1, ev_ptr);
        emit_mov_imm64(&mut code, 2, 0x1f_0003);
        emit_mov_imm64(&mut code, 8, 0);
        emit_mov_imm64(&mut code, 9, 0);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 1, 0, 0, 0]); // signaled
        emit_syscall(&mut code, nt_nr("NtCreateEvent"));
        // Dup event with DUPLICATE_CLOSE_SOURCE = 1
        emit_mov_imm64(&mut code, 1, u64::MAX);
        emit_load_reg_mem(&mut code, 2, ev_ptr);
        emit_mov_imm64(&mut code, 8, u64::MAX);
        emit_mov_imm64(&mut code, 9, dup_ev_ptr);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]); // access
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]); // attrs
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x38, 1, 0, 0, 0]); // close_source
        emit_syscall(&mut code, nt_nr("NtDuplicateObject"));
        // Dup current thread pseudo-handle
        emit_mov_imm64(&mut code, 1, u64::MAX);
        emit_mov_imm64(&mut code, 2, u64::MAX - 1);
        emit_mov_imm64(&mut code, 8, u64::MAX);
        emit_mov_imm64(&mut code, 9, dup_th_ptr);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x30, 0, 0, 0, 0]);
        code.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x38, 0, 0, 0, 0]);
        emit_syscall(&mut code, nt_nr("NtDuplicateObject"));
        emit_mov_imm64(&mut code, 1, u64::MAX);
        emit_mov_imm64(&mut code, 2, 13);
        emit_syscall(&mut code, nt_nr("NtTerminateProcess"));

        session.memory.write(code_base, &code).unwrap();
        session
            .memory
            .protect(
                code_base,
                0x4000,
                Permissions {
                    read: true,
                    write: false,
                    execute: true,
                },
            )
            .unwrap();
        assert_eq!(session.run_unit_test(code_base, stack_base).unwrap(), 13);
        let orig_ev = read_u64(&session.memory, ev_ptr).unwrap();
        let dup_ev = read_u64(&session.memory, dup_ev_ptr).unwrap();
        let dup_th = read_u64(&session.memory, dup_th_ptr).unwrap();
        assert_ne!(orig_ev, dup_ev);
        assert_eq!(session.nt.local_event_signaled(orig_ev), None);
        assert_eq!(session.nt.local_event_signaled(dup_ev), Some(true));
        assert!(dup_th >= 0x6000_0000);
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn display_dc_reports_the_current_mode_refresh_until_deleted() {
        let (mut session, _, mode, _) = m2_fixture();
        session
            .memory
            .write(mode + 68, &220u16.to_le_bytes())
            .unwrap();
        assert_eq!(
            enum_display_settings(&mut session.memory, u32::MAX, mode).unwrap(),
            1
        );
        let hz = read_u64(&session.memory, mode + 184).unwrap() as u32;
        assert_eq!(hz, 60);
        let fronts = session.fronts.as_mut().unwrap();
        let mut call = |op, dc, index| {
            fronts
                .dispatch(op, &mut session.memory, &[dc, index, 0, 0, 0, 0, 0, 0])
                .unwrap()
        };
        let dc = call(FrontCall::GdiCreateCompatibleDc, 0, 0);
        let caps = front_export("gdi32.dll", "GetDeviceCaps").unwrap();
        assert_eq!(call(caps, dc, 116), u64::from(hz));
        assert_eq!(call(caps, dc, 8), u64::from(DESKTOP.0));
        assert_eq!(call(FrontCall::GdiDeleteObject, dc, 0), 1);
        assert_eq!(call(caps, dc, 116), 0);
    }

    // spec: EXEC-AMD64-74
    #[test]
    fn events_dup_and_win32k_calls() {
        let (mut session, code_base, data_base, stack_base) = m2_fixture();
        // 1. Pattern brush tiles pixels and survives deleting the source bitmap.
        let fronts = session.fronts.as_mut().unwrap();
        let dc = fronts
            .dispatch(
                FrontCall::GdiCreateCompatibleDc,
                &mut session.memory,
                &[0; 8],
            )
            .unwrap();
        // Create a 4x4 target DIBSection and select it into dc to read back tiled pixels.
        let bmi = data_base + 0x200;
        let dst_bits_ptr = data_base + 0x240;
        write_u32(&mut session.memory, bmi, 40).unwrap();
        write_u32(&mut session.memory, bmi + 4, 4).unwrap();
        write_u32(&mut session.memory, bmi + 8, 4).unwrap();
        let dst_bmp = fronts
            .dispatch(
                FrontCall::GdiCreateDibSection,
                &mut session.memory,
                &[dc, bmi, 0, dst_bits_ptr, 0, 0, 0, 0],
            )
            .unwrap();
        let dst_pixels = read_u64(&session.memory, dst_bits_ptr).unwrap();
        fronts
            .dispatch(
                FrontCall::GdiSelectObject,
                &mut session.memory,
                &[dc, dst_bmp, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
        let pat_bmp = fronts.create_bitmap(&mut session.memory, 2, 2).unwrap();
        let mut obj = [0u8; 32];
        fronts
            .write_bitmap_object(&mut session.memory, pat_bmp, 32, data_base)
            .unwrap();
        session.memory.read(data_base, &mut obj).unwrap();
        let pat_pixels = u64::from_le_bytes(obj[24..32].try_into().unwrap());
        let color = 0xff11_2233u32;
        for i in 0..4u64 {
            write_u32(&mut session.memory, pat_pixels + i * 4, color).unwrap();
        }
        let brush = fronts
            .create_pattern_brush(&mut session.memory, pat_bmp)
            .unwrap();
        assert_eq!(
            fronts
                .dispatch(
                    FrontCall::GdiDeleteObject,
                    &mut session.memory,
                    &[pat_bmp, 0, 0, 0, 0, 0, 0, 0]
                )
                .unwrap(),
            1
        );
        fronts
            .dispatch(
                FrontCall::GdiSelectObject,
                &mut session.memory,
                &[dc, brush, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
        fronts
            .dispatch(
                FrontCall::GdiPatBlt,
                &mut session.memory,
                &[dc, 0, 0, 4, 4, 0x00f0_0021, 0, 0],
            )
            .unwrap();
        for i in 0..16u64 {
            let mut px = [0u8; 4];
            session.memory.read(dst_pixels + i * 4, &mut px).unwrap();
            assert_eq!(u32::from_le_bytes(px), color, "pixel {i} mismatch");
        }
        // 2. NtUserSetWindowPos moves/resizes/shows/hides.
        let hwnd = fronts
            .dispatch(
                FrontCall::UserCreateWindow,
                &mut session.memory,
                &[0, 0, 0, 0, 10, 20, 100, 80],
            )
            .unwrap();
        assert_eq!(
            fronts
                .set_window_pos(&mut session.memory, hwnd, 30, 40, 200, 150, 0x40)
                .unwrap(),
            1
        );
        // spec: EXEC-AMD64-61
        let mode = data_base + 0x500;
        session
            .memory
            .write(mode + 68, &220u16.to_le_bytes())
            .unwrap();
        assert_eq!(
            enum_display_settings(&mut session.memory, u32::MAX, mode).unwrap(),
            1
        );
        assert_eq!(
            read_u64(&session.memory, mode + 172).unwrap(),
            1920 | (1080 << 32)
        );
        assert_eq!(
            enum_display_settings(&mut session.memory, 0, mode).unwrap(),
            1
        );
        assert_eq!(
            read_u64(&session.memory, mode + 172).unwrap(),
            640 | (480 << 32)
        );
        assert_eq!(
            enum_display_settings(&mut session.memory, 100, mode).unwrap(),
            0
        );
        // 3. Guest-executed NtUserEnumDisplayMonitors, NtUserSystemParametersInfo, NtUserCallTwoParam.
        let cb_va = code_base + 0x400;
        let cb_rect_out = data_base + 0x100;
        let cb_lparam_out = data_base + 0x110;
        let spi_workarea = data_base + 0x120;
        let spi_wheel = data_base + 0x140;
        let vscreen = data_base + 0x150;
        let mut cb = Vec::new();
        // Callback(hmon=rcx, hdc=rdx, lprc=r8, lparam=r9)
        // Store lparam at cb_lparam_out and right/bottom from [r8+8] at cb_rect_out.
        emit_mov_imm64(&mut cb, 11, cb_lparam_out);
        cb.extend_from_slice(&[0x4d, 0x89, 0x0b]); // mov [r11], r9
        cb.extend_from_slice(&[0x49, 0x8b, 0x40, 0x08]); // mov rax, [r8+8]
        emit_mov_mem_rax(&mut cb, cb_rect_out);
        emit_mov_imm64(&mut cb, 0, 1);
        cb.push(0xc3); // ret

        let mut main = Vec::new();
        emit_mov_imm64(&mut main, 1, 0);
        emit_mov_imm64(&mut main, 2, 0);
        emit_mov_imm64(&mut main, 8, cb_va);
        emit_mov_imm64(&mut main, 9, 0x55aa);
        emit_syscall(&mut main, w32k_nr("NtUserEnumDisplayMonitors"));
        // SPI_GETWORKAREA
        emit_mov_imm64(&mut main, 1, 0x30);
        emit_mov_imm64(&mut main, 2, 0);
        emit_mov_imm64(&mut main, 8, spi_workarea);
        emit_mov_imm64(&mut main, 9, 0);
        emit_syscall(&mut main, w32k_nr("NtUserSystemParametersInfo"));
        // SPI_GETWHEELSCROLLLINES
        emit_mov_imm64(&mut main, 1, 0x68);
        emit_mov_imm64(&mut main, 2, 0);
        emit_mov_imm64(&mut main, 8, spi_wheel);
        emit_mov_imm64(&mut main, 9, 0);
        emit_syscall(&mut main, w32k_nr("NtUserSystemParametersInfo"));
        // NtUserCallTwoParam(vscreen, 0, 8 = GetVirtualScreenRect)
        emit_mov_imm64(&mut main, 1, vscreen);
        emit_mov_imm64(&mut main, 2, 0);
        emit_mov_imm64(&mut main, 8, 8);
        emit_syscall(&mut main, w32k_nr("NtUserCallTwoParam"));
        // Unsupported display configuration queries must return ERROR_NOT_SUPPORTED (50),
        // not ERROR_SUCCESS (0) with uninitialized counts.
        emit_mov_imm64(&mut main, 1, 0);
        emit_mov_imm64(&mut main, 2, 0);
        emit_mov_imm64(&mut main, 8, 0);
        emit_syscall(&mut main, w32k_nr("NtUserGetDisplayConfigBufferSizes"));
        let disp_cfg_out = data_base + 0x560;
        emit_mov_imm64(&mut main, 7, disp_cfg_out);
        main.extend_from_slice(&[0x48, 0x89, 0x07]); // mov [rdi], rax
        emit_mov_imm64(&mut main, 1, u64::MAX);
        emit_mov_imm64(&mut main, 2, 42);
        emit_syscall(&mut main, nt_nr("NtTerminateProcess"));

        session.memory.write(code_base, &main).unwrap();
        session.memory.write(cb_va, &cb).unwrap();
        session
            .memory
            .protect(
                code_base,
                0x4000,
                Permissions {
                    read: true,
                    write: false,
                    execute: true,
                },
            )
            .unwrap();
        assert_eq!(session.run_unit_test(code_base, stack_base).unwrap(), 42);
        assert_eq!(read_u64(&session.memory, cb_lparam_out).unwrap(), 0x55aa);
        assert_eq!(
            read_u64(&session.memory, cb_rect_out).unwrap(),
            1920u64 | (1080u64 << 32)
        );
        let mut rect = [0u8; 16];
        session.memory.read(spi_workarea, &mut rect).unwrap();
        assert_eq!(i32::from_le_bytes(rect[8..12].try_into().unwrap()), 1920);
        assert_eq!(i32::from_le_bytes(rect[12..16].try_into().unwrap()), 1080);
        let mut wheel = [0u8; 4];
        session.memory.read(spi_wheel, &mut wheel).unwrap();
        assert_eq!(u32::from_le_bytes(wheel), 3);
        session.memory.read(vscreen, &mut rect).unwrap();
        assert_eq!(i32::from_le_bytes(rect[8..12].try_into().unwrap()), 1920);
        assert_eq!(i32::from_le_bytes(rect[12..16].try_into().unwrap()), 1080);
        assert_eq!(read_u64(&session.memory, disp_cfg_out).unwrap(), 50);
        assert!(session.nt.missing.is_empty(), "{:?}", session.nt.missing);
    }

    fn minimal_pe64_with_section(section_name: &[u8; 8], body: &[u8]) -> Vec<u8> {
        let mut pe = vec![0u8; 0x400 + body.len().div_ceil(0x200) * 0x200];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        // PE signature
        pe[0x40..0x44].copy_from_slice(b"PE\0\0");
        // COFF header at 0x44
        pe[0x44..0x46].copy_from_slice(&0x8664u16.to_le_bytes()); // AMD64
        pe[0x46..0x48].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections
        pe[0x54..0x56].copy_from_slice(&0xf0u16.to_le_bytes()); // SizeOfOptionalHeader
        pe[0x56..0x58].copy_from_slice(&0x22u16.to_le_bytes()); // ExecutableImage | LargeAddressAware
        // Optional header PE32+ at 0x58
        pe[0x58..0x5a].copy_from_slice(&0x20bu16.to_le_bytes());
        pe[0x58 + 16..0x58 + 20].copy_from_slice(&0x1000u32.to_le_bytes()); // EntryRVA
        pe[0x58 + 24..0x58 + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes()); // ImageBase
        pe[0x58 + 32..0x58 + 36].copy_from_slice(&0x1000u32.to_le_bytes()); // SectionAlignment
        pe[0x58 + 36..0x58 + 40].copy_from_slice(&0x200u32.to_le_bytes()); // FileAlignment
        pe[0x58 + 56..0x58 + 60].copy_from_slice(&0x2000u32.to_le_bytes()); // SizeOfImage
        pe[0x58 + 60..0x58 + 64].copy_from_slice(&0x400u32.to_le_bytes()); // SizeOfHeaders
        pe[0x58 + 108..0x58 + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes
        // Section header at 0x58 + 0xf0 = 0x148
        let sh = 0x148;
        pe[sh..sh + 8].copy_from_slice(section_name);
        pe[sh + 8..sh + 12].copy_from_slice(&(body.len() as u32).to_le_bytes()); // VirtualSize
        pe[sh + 12..sh + 16].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
        pe[sh + 16..sh + 20]
            .copy_from_slice(&((body.len().div_ceil(0x200) * 0x200) as u32).to_le_bytes());
        pe[sh + 20..sh + 24].copy_from_slice(&0x400u32.to_le_bytes()); // PointerToRawData
        pe[sh + 36..sh + 40].copy_from_slice(&0x4000_0040u32.to_le_bytes());
        pe[0x400..0x400 + body.len()].copy_from_slice(body);
        pe
    }

    // spec: EXEC-AMD64-75
    #[test]
    fn memory_apiset_and_paths_vm_ex_release_and_high_reservation() {
        let (mut session, _code_base, data_base, _stack_base) = m2_fixture();
        let base_ptr = data_base;
        let size_ptr = data_base + 8;

        // 1. NtAllocateVirtualMemoryEx with MEM_RESERVE | MEM_COMMIT (0x3000) and PAGE_READWRITE (4).
        write_u64(&mut session.memory, base_ptr, 0).unwrap();
        write_u64(&mut session.memory, size_ptr, PAGE * 2).unwrap();
        let mut st = ScalarState::new(0);
        st.regs[0] = u64::from(nt_nr("NtAllocateVirtualMemoryEx"));
        st.regs[RCX] = u64::MAX;
        st.regs[RDX] = base_ptr;
        st.regs[R8] = size_ptr;
        st.regs[R9] = 0x3000;
        st.regs[RSP] = data_base + 0x1000;
        write_u64(&mut session.memory, st.regs[RSP] + 0x28, 4).unwrap(); // protect
        write_u64(&mut session.memory, st.regs[RSP] + 0x30, 0).unwrap(); // ext_params
        write_u64(&mut session.memory, st.regs[RSP] + 0x38, 0).unwrap(); // ext_count
        assert!(matches!(
            session
                .nt
                .syscall(&mut session.memory, &mut st, None)
                .unwrap(),
            SyscallEffect::Status(0)
        ));
        let alloc = read_u64(&session.memory, base_ptr).unwrap();
        assert!(session.memory.page_permissions(alloc).is_some());
        assert!(session.memory.page_permissions(alloc + PAGE).is_some());
        session.memory.write(alloc, b"hi").unwrap();

        // 2. MEM_DECOMMIT unmaps only requested page, keeping reservation.
        write_u64(&mut session.memory, base_ptr, alloc).unwrap();
        write_u64(&mut session.memory, size_ptr, PAGE).unwrap();
        st.regs[0] = u64::from(nt_nr("NtFreeVirtualMemory"));
        st.regs[RCX] = u64::MAX;
        st.regs[RDX] = base_ptr;
        st.regs[R8] = size_ptr;
        st.regs[R9] = 0x4000; // MEM_DECOMMIT
        assert!(matches!(
            session
                .nt
                .syscall(&mut session.memory, &mut st, None)
                .unwrap(),
            SyscallEffect::Status(0)
        ));
        assert!(session.memory.page_permissions(alloc).is_none());
        assert!(session.memory.page_permissions(alloc + PAGE).is_some());

        // 3. MEM_RELEASE unmaps remaining pages and removes vm_allocs record.
        write_u64(&mut session.memory, base_ptr, alloc).unwrap();
        write_u64(&mut session.memory, size_ptr, 0).unwrap();
        st.regs[R9] = 0x8000; // MEM_RELEASE
        assert!(matches!(
            session
                .nt
                .syscall(&mut session.memory, &mut st, None)
                .unwrap(),
            SyscallEffect::Status(0)
        ));
        assert!(session.memory.page_permissions(alloc + PAGE).is_none());

        // 4. Private reservation arena extends beyond 4 GiB (0x4_0000_0000).
        write_u64(&mut session.memory, base_ptr, 0).unwrap();
        write_u64(&mut session.memory, size_ptr, 0x1_2000_0000).unwrap(); // 4.5 GiB VA reservation
        st.regs[0] = u64::from(nt_nr("NtAllocateVirtualMemory"));
        st.regs[RCX] = u64::MAX;
        st.regs[RDX] = base_ptr;
        st.regs[R8] = 0; // ZeroBits
        st.regs[R9] = size_ptr;
        write_u64(&mut session.memory, st.regs[RSP] + 0x28, 0x2000).unwrap(); // MEM_RESERVE
        write_u64(&mut session.memory, st.regs[RSP] + 0x30, 4).unwrap(); // PAGE_READWRITE
        assert!(matches!(
            session
                .nt
                .syscall(&mut session.memory, &mut st, None)
                .unwrap(),
            SyscallEffect::Status(0)
        ));
        let high = read_u64(&session.memory, base_ptr).unwrap();
        assert!(high >= 0x3_0000_0000);
        write_u64(&mut session.memory, base_ptr, high + 0x1_1000_0000).unwrap();
        write_u64(&mut session.memory, size_ptr, PAGE).unwrap();
        write_u64(&mut session.memory, st.regs[RSP] + 0x28, 0x1000).unwrap(); // MEM_COMMIT
        assert!(matches!(
            session
                .nt
                .syscall(&mut session.memory, &mut st, None)
                .unwrap(),
            SyscallEffect::Status(0)
        ));
        assert!(
            session
                .memory
                .page_permissions(high + 0x1_1000_0000)
                .is_some()
        );
    }

    // spec: EXEC-AMD64-75
    #[test]
    fn memory_apiset_and_paths_apiset_and_game_root_plugins() {
        let dir = std::env::temp_dir().join(format!("hitode-m3-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let prefix = dir.join("prefix");
        let game = dir.join("game");
        let dist_win = dir.join("dist_win");
        fs::create_dir_all(prefix.join("drive_c")).unwrap();
        fs::create_dir_all(game.join("sub")).unwrap();
        fs::create_dir_all(&dist_win).unwrap();

        let exe_bytes = minimal_pe64_with_section(b".text\0\0\0", &[0xc3]);
        fs::write(game.join("sample.exe"), &exe_bytes).unwrap();
        fs::write(game.join("plugin.dll"), b"MZ-plugin").unwrap();
        fs::write(game.join("sub/mod.dll"), b"MZ-mod").unwrap();
        copy_exe(&prefix, &game.join("sample.exe")).unwrap();
        assert!(prefix.join("drive_c/sample.exe").is_file());
        assert!(!prefix.join("drive_c/windows/system32/sample.exe").exists());

        let mut apiset_body = vec![0u8; 32];
        apiset_body[0..4].copy_from_slice(&6u32.to_le_bytes()); // version 6
        apiset_body[4..8].copy_from_slice(&32u32.to_le_bytes()); // size
        let apiset_dll = minimal_pe64_with_section(b".apiset\0", &apiset_body);

        let mut memory = GuestAddressSpace::new(4096);
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let rx = Permissions {
            read: true,
            write: false,
            execute: true,
        };
        let thunk_base = STACK_TOP - 0x40_0000;
        memory.map_zeroed(thunk_base, 0x10_0000, rx).unwrap();
        memory.map_zeroed(0x50_0000, 0x4000, rw).unwrap();
        let mut nt = Nt::new(prefix, dist_win);
        nt.set_game_root(game);
        let mut session = Session::for_unit_test(memory, nt, thunk_base, 0, 0);
        session.exe_name = "sample.exe".to_string();
        session.install_process(0x1_4000_0000, 0x48, 0x54).unwrap();
        assert_eq!(read_u64(&session.memory, session.teb + 0x40).unwrap(), 0x48);
        assert_eq!(read_u64(&session.memory, session.teb + 0x48).unwrap(), 0x54);
        assert_eq!(session.nt.image_path, r"\??\C:\sample.exe");

        // Verify CurrentDirectory (params+0x38) is C:\ and ImagePathName (params+0x60) is C:\sample.exe.
        let params = read_u64(&session.memory, session.peb + 0x20).unwrap();
        let read_us = |addr: u64| {
            let mut hdr = [0u8; 16];
            session.memory.read(addr, &mut hdr).unwrap();
            let len = u16::from_le_bytes(hdr[0..2].try_into().unwrap()) as usize;
            let ptr = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
            let mut raw = vec![0u8; len];
            session.memory.read(ptr, &mut raw).unwrap();
            let units: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16(&units).unwrap()
        };
        assert_eq!(read_us(params + 0x38), r"C:\");
        assert_eq!(read_us(params + 0x60), r"C:\sample.exe");

        // Install v6 .apiset section into PEB + 0x68.
        let api_va = session.install_api_set_map(&apiset_dll).unwrap();
        assert_eq!(
            read_u64(&session.memory, session.peb + 0x68).unwrap(),
            api_va
        );
        let mut hdr = [0u8; 8];
        session.memory.read(api_va, &mut hdr).unwrap();
        assert_eq!(u32::from_le_bytes(hdr[0..4].try_into().unwrap()), 6);
        assert_eq!(u32::from_le_bytes(hdr[4..8].try_into().unwrap()), 32);

        // Remove prefix copy of sample.exe to prove query_process(37) resolves from game_root.
        fs::remove_file(dir.join("prefix/drive_c/sample.exe")).unwrap();
        let mut st = ScalarState::new(0);
        st.regs[0] = u64::from(nt_nr("NtQueryInformationProcess"));
        st.regs[RCX] = u64::MAX;
        st.regs[RDX] = 37;
        st.regs[R8] = 0x50_0000;
        st.regs[R9] = 64;
        st.regs[RSP] = 0x50_2000;
        write_u64(&mut session.memory, st.regs[RSP] + 0x28, 0x50_0100).unwrap();
        assert!(matches!(
            session
                .nt
                .syscall(&mut session.memory, &mut st, None)
                .unwrap(),
            SyscallEffect::Status(0)
        ));
        assert_eq!(read_u64(&session.memory, 0x50_0100).unwrap(), 64);
        assert_eq!(read_u64(&session.memory, 0x50_0000).unwrap(), 0x1_4000_1000);

        // Open sibling and nested plugin DLLs from game_root via \??\C:\...
        for (guest_path, expected) in [
            (r"\??\C:\plugin.dll", b"MZ-plugin".as_slice()),
            (r"\??\C:\sub\mod.dll", b"MZ-mod".as_slice()),
        ] {
            let mut oa_buf = [0u8; 48];
            oa_buf[0..4].copy_from_slice(&48u32.to_le_bytes());
            let us_va = 0x50_0400;
            let name_va = 0x50_0500;
            let h_out = 0x50_0600;
            let iosb = 0x50_0610;
            let utf16: Vec<u8> = guest_path
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect();
            session.memory.write(name_va, &utf16).unwrap();
            let mut us = [0u8; 16];
            us[0..2].copy_from_slice(&(utf16.len() as u16).to_le_bytes());
            us[2..4].copy_from_slice(&(utf16.len() as u16).to_le_bytes());
            us[8..16].copy_from_slice(&name_va.to_le_bytes());
            session.memory.write(us_va, &us).unwrap();
            oa_buf[16..24].copy_from_slice(&us_va.to_le_bytes());
            session.memory.write(0x50_0300, &oa_buf).unwrap();

            let mut ost = ScalarState::new(0);
            ost.regs[0] = u64::from(nt_nr("NtOpenFile"));
            ost.regs[RCX] = h_out;
            ost.regs[RDX] = 0x8000_0000; // GENERIC_READ
            ost.regs[R8] = 0x50_0300;
            ost.regs[R9] = iosb;
            ost.regs[RSP] = 0x50_2000;
            write_u64(&mut session.memory, ost.regs[RSP] + 0x28, 1).unwrap();
            write_u64(&mut session.memory, ost.regs[RSP] + 0x30, 0).unwrap();
            assert!(matches!(
                session
                    .nt
                    .syscall(&mut session.memory, &mut ost, None)
                    .unwrap(),
                SyscallEffect::Status(0)
            ));
            let h = read_u64(&session.memory, h_out).unwrap();
            let read_buf = 0x50_0700;
            let mut rst = ScalarState::new(0);
            rst.regs[0] = u64::from(nt_nr("NtReadFile"));
            rst.regs[RCX] = h;
            rst.regs[RSP] = 0x50_2000;
            write_u64(&mut session.memory, rst.regs[RSP] + 0x28, iosb).unwrap();
            write_u64(&mut session.memory, rst.regs[RSP] + 0x30, read_buf).unwrap();
            write_u64(
                &mut session.memory,
                rst.regs[RSP] + 0x38,
                expected.len() as u64,
            )
            .unwrap();
            write_u64(&mut session.memory, rst.regs[RSP] + 0x40, 0).unwrap();
            assert!(matches!(
                session
                    .nt
                    .syscall(&mut session.memory, &mut rst, None)
                    .unwrap(),
                SyscallEffect::Status(0)
            ));
            let mut actual = vec![0u8; expected.len()];
            session.memory.read(read_buf, &mut actual).unwrap();
            assert_eq!(actual.as_slice(), expected);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    // spec: EXEC-AMD64-76
    #[test]
    fn seh_and_wndproc_hardware_fault_and_raise_exception() {
        let (mut session, code_base, data_base, stack_base) = m2_fixture();
        // Store .pdata + UNWIND_INFO in data_base (image_base = code_base, mapped range covers both).
        let pdata_va = data_base;
        let unwind_va = data_base + 0x20;
        let handler_va = code_base + 0x400;
        let resume_ptr = data_base + 0x100;
        let code_log1 = data_base + 0x110;
        let code_log2 = data_base + 0x118;
        let fault_count = data_base + 0x120;
        let exc_rec_va = data_base + 0x200;

        // RUNTIME_FUNCTION covering code_base..code_base+0x200
        let image_base = code_base;
        let pdata_rva = (unwind_va - image_base) as u32;
        let handler_rva = (handler_va - image_base) as u32;
        write_u32(&mut session.memory, pdata_va, 0).unwrap();
        write_u32(&mut session.memory, pdata_va + 4, 0x200).unwrap();
        write_u32(&mut session.memory, pdata_va + 8, pdata_rva).unwrap();
        // UNWIND_INFO: version=1, flags=UNW_FLAG_EHANDLER (0x01) -> byte 0 = 0x09, 0 codes
        session.memory.write(unwind_va, &[0x09, 0, 0, 0]).unwrap();
        write_u32(&mut session.memory, unwind_va + 4, handler_rva).unwrap();
        session
            .seh
            .add_static(super::super::seh::StaticModulePdata {
                image_base,
                image_size: 0x20_0000,
                pdata_va,
                functions: vec![adv_pe::Pe64RuntimeFunction {
                    begin_rva: 0,
                    end_rva: 0x200,
                    unwind_data: pdata_rva,
                }],
            });

        // Handler(rcx=exc_rec, rdx=frame, r8=ctx, r9=disp)
        // Records exception code into code_log1 (if count==0) or code_log2 (if count==1),
        // sets ctx.Rip = [resume_ptr], ctx.Rax = 0xbeef, increments fault_count, returns 0.
        let mut h = Vec::new();
        h.extend_from_slice(&[0x8b, 0x01]); // mov eax, [rcx] (ExceptionCode)
        emit_mov_imm64(&mut h, 10, fault_count);
        h.extend_from_slice(&[0x4d, 0x8b, 0x1a]); // mov r11, [r10] (count)
        h.extend_from_slice(&[0x49, 0xff, 0x02]); // inc qword ptr [r10]
        h.extend_from_slice(&[0x4d, 0x85, 0xdb]); // test r11, r11
        h.extend_from_slice(&[0x75, 0x0c]); // jnz second (+12 bytes)
        // first:
        emit_mov_imm64(&mut h, 10, code_log1); // 10 bytes
        h.extend_from_slice(&[0xeb, 0x0a]); // jmp store (+10 bytes)
        // second:
        emit_mov_imm64(&mut h, 10, code_log2); // 10 bytes
        // store:
        h.extend_from_slice(&[0x41, 0x89, 0x02]); // mov [r10], eax
        // ctx.Rip = [resume_ptr]
        emit_mov_imm64(&mut h, 10, resume_ptr);
        h.extend_from_slice(&[0x4d, 0x8b, 0x12]); // mov r10, [r10]
        h.extend_from_slice(&[0x4d, 0x89, 0x90, 0xf8, 0x00, 0x00, 0x00]); // mov [r8+0xf8], r10
        // ctx.Rax = 0xbeef
        emit_mov_imm64(&mut h, 10, 0xbeef);
        h.extend_from_slice(&[0x4d, 0x89, 0x50, 0x78]); // mov [r8+0x78], r10
        // return ExceptionContinueExecution (0)
        h.extend_from_slice(&[0x31, 0xc0, 0xc3]); // xor eax, eax; ret

        // Prepare EXCEPTION_RECORD for NtRaiseException (code 0xe06d_7363)
        write_u32(&mut session.memory, exc_rec_va, 0xe06d_7363).unwrap();

        let mut main = vec![0x48, 0x83, 0xec, 0x40]; // sub rsp, 0x40
        // First resume target placeholder
        let patch1_idx = main.len() + 2;
        emit_mov_imm64(&mut main, 0, 0);
        emit_mov_mem_rax(&mut main, resume_ptr);
        // Trigger hardware divide by zero: xor edx, edx; xor ecx, ecx; idiv rcx
        main.extend_from_slice(&[0x31, 0xd2, 0x31, 0xc9, 0x48, 0xf7, 0xf9]);
        let resume1_va = code_base + main.len() as u64;
        main[patch1_idx..patch1_idx + 8].copy_from_slice(&resume1_va.to_le_bytes());
        // Save recovered RAX (should be 0xbeef) into data_base + 0x130
        emit_mov_mem_rax(&mut main, data_base + 0x130);
        // Set second resume target and invoke NtRaiseException(exc_rec_va, 0, 1)
        let patch2_idx = main.len() + 2;
        emit_mov_imm64(&mut main, 0, 0);
        emit_mov_mem_rax(&mut main, resume_ptr);
        emit_mov_imm64(&mut main, 1, exc_rec_va);
        emit_mov_imm64(&mut main, 2, 0);
        emit_mov_imm64(&mut main, 8, 1); // first_chance = TRUE
        emit_syscall(&mut main, nt_nr("NtRaiseException"));
        let resume2_va = code_base + main.len() as u64;
        main[patch2_idx..patch2_idx + 8].copy_from_slice(&resume2_va.to_le_bytes());
        emit_mov_imm64(&mut main, 1, u64::MAX);
        emit_mov_imm64(&mut main, 2, 55);
        emit_syscall(&mut main, nt_nr("NtTerminateProcess"));

        session.memory.write(code_base, &main).unwrap();
        session.memory.write(handler_va, &h).unwrap();
        session
            .memory
            .protect(
                code_base,
                0x4000,
                Permissions {
                    read: true,
                    write: false,
                    execute: true,
                },
            )
            .unwrap();
        assert_eq!(session.run_unit_test(code_base, stack_base).unwrap(), 55);
        assert_eq!(read_u64(&session.memory, fault_count).unwrap(), 2);
        assert_eq!(
            read_u64(&session.memory, code_log1).unwrap() as u32,
            0xc000_0094
        );
        assert_eq!(
            read_u64(&session.memory, code_log2).unwrap() as u32,
            0xe06d_7363
        );
        assert_eq!(
            read_u64(&session.memory, data_base + 0x130).unwrap(),
            0xbeef
        );
    }

    // spec: EXEC-AMD64-61
    #[test]
    fn message_box_passes_unicode_to_the_host_and_returns_its_button() {
        let (mut session, entry, data, stack) = m2_fixture();
        session.memory.write(data, &[0x42, 0x30, 0, 0]).unwrap();
        session.memory.write(data + 8, &[65, 0, 0, 0]).unwrap();
        let (tx, events) = std::sync::mpsc::channel();
        let (dialogs, rx) = std::sync::mpsc::channel();
        let (frames, _frames) = std::sync::mpsc::sync_channel(1);
        session.host = Some(WineHostBridge {
            dialogs: Some(dialogs),
            dialog_sets: None,
            audio: None,
            frames,
            events,
            wake: Box::new(|| {}),
            codepage: None,
            arguments: None,
            closed: None,
            #[cfg(feature = "gpu")]
            display_gpu: None,
        });
        let mut state = ScalarState::new(entry);
        state.regs[RSP] = stack - 0x28;
        state.regs[RDX] = data;
        state.regs[R8] = data + 8;
        state.regs[R9] = 0x44;
        let mut threads = threads::ThreadTable::new(
            state,
            session.teb,
            stack,
            stack - 0x2_0000,
            entry,
            None,
            1,
            session.peb,
            session.teb - 0x10_0000,
            0,
            0,
        );
        tx.send(WineHostEvent::MessageBoxResult(7)).unwrap();
        session
            .dispatch(Thunk::Front(FrontCall::UserMessageBoxW), &mut threads)
            .unwrap();
        let dialog = rx.try_recv().unwrap();
        assert_eq!(dialog.text, "あ");
        assert_eq!(dialog.caption, "A");
        assert_eq!(dialog.flags, 0x44);
        assert_eq!(threads.current().state.regs[0], 7);
    }

    #[cfg(feature = "gpu")]
    #[test]
    fn native_display_session_skips_duplicate_present_bgra_for_surface_store_and_video() {
        let (mut session, _entry, _data, _stack) = m2_fixture();
        let (_tx, events) = std::sync::mpsc::channel();
        let (frames, frames_rx) = std::sync::mpsc::sync_channel(4);
        let gpu = adv_device::gpu::Gpu::request(false).expect("execution GPU");
        session.host = Some(WineHostBridge {
            dialogs: None,
            dialog_sets: None,
            audio: None,
            frames,
            events,
            wake: Box::new(|| {}),
            codepage: None,
            arguments: None,
            closed: None,
            display_gpu: Some(gpu),
        });
        let fronts = session.fronts.as_mut().unwrap();
        fronts.set_native_present(true);
        let buf = 0x2_0000u64;
        session
            .memory
            .map_zeroed(
                buf,
                PAGE,
                Permissions {
                    read: true,
                    write: true,
                    execute: false,
                },
            )
            .unwrap();
        session
            .memory
            .write(buf, &[10, 20, 30, 255, 40, 50, 60, 255])
            .unwrap();
        let sink = fronts
            .sample_sink(&mut session.memory, true, 0, (2, 1))
            .unwrap();
        let mut a = [0u64; 8];
        a[0] = sink;
        a[5] = buf;
        a[6] = 8;
        assert_eq!(
            fronts
                .sample_callback(&mut session.memory, "OnProcessSample", &a, 0)
                .unwrap(),
            0
        );
        assert_eq!(fronts.presented(), 1);
        assert_eq!(fronts.presented_native(), 0);

        session.pump_host_bridge();
        assert_eq!(session.last_sent_present, 1);
        assert!(
            frames_rx.try_recv().is_err(),
            "native display sessions must not emit duplicate CPU frames over SurfaceStore"
        );
    }

    #[test]
    fn crt_fast_hook_accelerates_large_window_copies_and_falls_back_for_small_or_watched() {
        let (mut session, entry, _data, stack) = m2_fixture();
        // Replace sparse memory with a windowed address space so `try_window_copy`
        // and `try_window_fill` exercise the real LowWindow fast path.
        session.memory = GuestAddressSpace::new_windowed(1024);
        let rwx = Permissions {
            read: true,
            write: true,
            execute: true,
        };
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let code_base = 0x20_0000u64;
        let data_base = 0x30_0000u64;
        session.memory.map_zeroed(code_base, 2 * PAGE, rwx).unwrap();
        session.memory.map_zeroed(data_base, 4 * PAGE, rw).unwrap();
        session.memory.map_zeroed(stack - PAGE, PAGE, rw).unwrap();

        // 1. Tail-jump `memmove` export (`e9 rel32` + 11 NOPs) -> body at +0x100
        //    which sets rax = 0xdead and returns so we can tell when guest fallback ran.
        let memmove_va = code_base;
        let memmove_body = code_base + 0x100;
        let rel = (memmove_body as i64 - (memmove_va + 5) as i64) as i32;
        let mut tail_jump = [0x90u8; 16];
        tail_jump[0] = 0xe9;
        tail_jump[1..5].copy_from_slice(&rel.to_le_bytes());
        session.memory.write(memmove_va, &tail_jump).unwrap();
        // mov eax, 0xdead; ret
        session
            .memory
            .write(memmove_body, &[0xb8, 0xad, 0xde, 0x00, 0x00, 0xc3])
            .unwrap();
        session.install_crt_fast_hook(memmove_va, false).unwrap();

        // 2. Straight-line `memset` export (>= 14 bytes of FlowControl::Next)
        //    returning rax = 0xbeef when guest fallback runs.
        let memset_va = code_base + 0x200;
        let mut memset_orig = [0x90u8; 24];
        memset_orig[16..22].copy_from_slice(&[0xb8, 0xef, 0xbe, 0x00, 0x00, 0xc3]);
        session.memory.write(memset_va, &memset_orig).unwrap();
        session.install_crt_fast_hook(memset_va, true).unwrap();

        // Helper: run one call to `fn_va(rcx, rdx, r8)` until it returns to `stop_rip`.
        let stop_rip = entry;
        let run_call = |session: &mut Session, fn_va: u64, rcx: u64, rdx: u64, r8: u64| -> u64 {
            let sp = stack - 8;
            session.memory.write(sp, &stop_rip.to_le_bytes()).unwrap();
            let mut state = ScalarState::new(fn_va);
            state.regs[RSP] = sp;
            state.regs[RCX] = rcx;
            state.regs[RDX] = rdx;
            state.regs[R8] = r8;
            let mut threads = threads::ThreadTable::new(
                state,
                session.teb,
                stack,
                stack - PAGE,
                fn_va,
                None,
                1,
                session.peb,
                session.teb - 0x10_0000,
                0,
                0,
            );
            for _ in 0..32 {
                let rip = threads.current().state.rip;
                if rip == stop_rip {
                    return threads.current().state.regs[0];
                }
                if let Some(thunk) = session.thunks.lookup(rip) {
                    session.dispatch(thunk, &mut threads).unwrap();
                    continue;
                }
                threads
                    .current_mut()
                    .state
                    .step(&mut session.memory)
                    .unwrap();
            }
            panic!("CRT call did not return");
        };

        // Small copy (< 4096) must bypass host thunk and run guest fallback (`0xdead`).
        assert_eq!(
            run_call(&mut session, memmove_va, data_base, data_base + 64, 1024),
            0xdead
        );
        // Small memset (< 4096) must bypass host thunk and run guest fallback (`0xbeef`).
        assert_eq!(
            run_call(&mut session, memset_va, data_base, 0x55, 1024),
            0xbeef
        );

        // Large memset (>= 4096) runs host fast path and truncates fill value to u8.
        assert_eq!(
            run_call(&mut session, memset_va, data_base, 0x1234_56ab, 4096),
            data_base
        );
        let mut check = vec![0u8; 4096];
        session.memory.read(data_base, &mut check).unwrap();
        assert!(check.iter().all(|&b| b == 0xab));

        // Large overlapping memmove (>= 4096) runs host fast path accurately.
        let mut pattern = vec![0u8; 4096];
        for (i, b) in pattern.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7).wrapping_add(3);
        }
        session.memory.write(data_base, &pattern).unwrap();
        assert_eq!(
            run_call(&mut session, memmove_va, data_base + 128, data_base, 4096),
            data_base + 128
        );
        session.memory.read(data_base + 128, &mut check).unwrap();
        assert_eq!(check.as_slice(), pattern.as_slice());

        // Watching destination page forces host thunk to redirect to guest fallback (`0xdead`)
        // without modifying destination bytes.
        let _ = session.memory.watch_code(data_base + 2 * PAGE, 16);
        assert_eq!(
            run_call(
                &mut session,
                memmove_va,
                data_base + 2 * PAGE,
                data_base,
                4096
            ),
            0xdead
        );
        let mut untouched = [0xffu8; 16];
        session
            .memory
            .read(data_base + 2 * PAGE, &mut untouched)
            .unwrap();
        assert_eq!(untouched, [0u8; 16]);
    }

    // spec: EXEC-AMD64-65, EXEC-AMD64-76
    #[test]
    fn host_click_resumes_a_single_thread_waiting_for_a_window_message() {
        let (mut session, entry, msg, stack) = m2_fixture();
        let hwnd = session
            .fronts
            .as_mut()
            .unwrap()
            .dispatch(
                FrontCall::UserCreateWindow,
                &mut session.memory,
                &[0, 0, 0, 0, 10, 20, 320, 240],
            )
            .unwrap();
        assert_ne!(hwnd, 0);
        let (tx, events) = std::sync::mpsc::channel();
        let (frames, _rx) = std::sync::mpsc::sync_channel(1);
        session.host = Some(WineHostBridge {
            dialogs: None,
            dialog_sets: None,
            audio: None,
            frames,
            events,
            wake: Box::new(|| {}),
            codepage: None,
            arguments: None,
            closed: None,
            #[cfg(feature = "gpu")]
            display_gpu: None,
        });
        let mut state = ScalarState::new(entry);
        state.regs[RSP] = stack - 0x28;
        let mut threads = threads::ThreadTable::new(
            state,
            session.teb,
            stack,
            stack - 0x2_0000,
            entry,
            None,
            1,
            session.peb,
            session.teb - 0x10_0000,
            0,
            0,
        );
        assert!(matches!(
            session
                .dispatch_get_message(&mut threads, &[msg, hwnd, 0x201, 0x201, 0, 0, 0, 0], false)
                .unwrap(),
            DispatchStep::Yield
        ));
        assert!(!threads.current().is_runnable());
        tx.send(WineHostEvent::Input {
            message: 0x201,
            wparam: 1,
            lparam: 12 | (15 << 16),
        })
        .unwrap();
        session.pump_host_bridge();
        session.poll_waiting_threads(&mut threads).unwrap();
        assert!(threads.current().is_runnable());
        assert_eq!(threads.current().state.regs[0], 1);
        assert_eq!(read_u64(&session.memory, msg).unwrap(), hwnd);
        assert_eq!(
            read_u64(&session.memory, msg + 24).unwrap(),
            12 | (15 << 16)
        );
        assert_eq!(
            read_u64(&session.memory, msg + 36).unwrap(),
            22 | (35 << 32)
        );
    }

    // spec: DEV-AUDIO-9
    #[test]
    fn ds_enumerate_callbacks_report_primary_then_playback_device() {
        let (mut session, code_base, data_base, stack) = m2_fixture();
        let cb_va = code_base + 0x400;
        let cb_false_va = code_base + 0x500;
        let (count_at, guid_at, desc_at, ctx_at) =
            (data_base, data_base + 8, data_base + 16, data_base + 24);
        let mut cb = Vec::new();
        emit_mov_imm64(&mut cb, 10, count_at);
        cb.extend_from_slice(&[0x49, 0x8b, 0x02]); // mov rax, [r10]
        cb.extend_from_slice(&[0x48, 0xff, 0xc0]); // inc rax
        cb.extend_from_slice(&[0x49, 0x89, 0x02]); // mov [r10], rax
        emit_mov_imm64(&mut cb, 10, guid_at);
        cb.extend_from_slice(&[0x49, 0x89, 0x0a]); // mov [r10], rcx
        emit_mov_imm64(&mut cb, 10, desc_at);
        cb.extend_from_slice(&[0x49, 0x89, 0x12]); // mov [r10], rdx
        emit_mov_imm64(&mut cb, 10, ctx_at);
        cb.extend_from_slice(&[0x4d, 0x89, 0x0a]); // mov [r10], r9
        emit_mov_imm64(&mut cb, 0, 1);
        cb.push(0xc3); // ret
        let mut cb_false = Vec::new();
        emit_mov_imm64(&mut cb_false, 10, count_at);
        cb_false.extend_from_slice(&[0x49, 0x8b, 0x02, 0x48, 0xff, 0xc0, 0x49, 0x89, 0x02]);
        cb_false.extend_from_slice(&[0x31, 0xc0, 0xc3]); // xor eax, eax; ret
        session.memory.write(cb_va, &cb).unwrap();
        session.memory.write(cb_false_va, &cb_false).unwrap();
        session
            .memory
            .protect(
                code_base,
                0x4000,
                Permissions {
                    read: true,
                    write: false,
                    execute: true,
                },
            )
            .unwrap();

        let mut state = ScalarState::new(code_base);
        state.regs[RSP] = stack - 0x28;
        let mut threads = threads::ThreadTable::new(
            state,
            session.teb,
            stack,
            stack - 0x2_0000,
            code_base,
            None,
            1,
            session.peb,
            session.teb - 0x10_0000,
            0,
            0,
        );
        assert_eq!(
            session
                .dispatch_ds_enumerate(&mut threads, &[cb_va, 0x77, 0, 0, 0, 0, 0, 0], true)
                .unwrap(),
            0
        );
        assert_eq!(read_u64(&session.memory, count_at).unwrap(), 2);
        assert_eq!(read_u64(&session.memory, ctx_at).unwrap(), 0x77);
        let guid_ptr = read_u64(&session.memory, guid_at).unwrap();
        assert_ne!(guid_ptr, 0);
        let mut guid = [0u8; 16];
        session.memory.read(guid_ptr, &mut guid).unwrap();
        assert_eq!(guid, PLAYBACK_DEVICE_GUID);
        let desc_ptr = read_u64(&session.memory, desc_at).unwrap();
        let mut wide = [0u8; 32];
        session.memory.read(desc_ptr, &mut wide).unwrap();
        let units: Vec<u16> = wide
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        assert!(String::from_utf16_lossy(&units).starts_with("Speakers"));

        write_u64(&mut session.memory, count_at, 0).unwrap();
        assert_eq!(
            session
                .dispatch_ds_enumerate(&mut threads, &[cb_false_va, 0, 0, 0, 0, 0, 0, 0], false)
                .unwrap(),
            0
        );
        assert_eq!(read_u64(&session.memory, count_at).unwrap(), 1);
    }

    // spec: EXEC-AMD64-76
    #[test]
    fn seh_and_wndproc_cooperative_get_message_and_guest_wndproc() {
        let (mut session, code_base, data_base, stack_base) = m2_fixture();
        session.register_front_thunks().unwrap();
        let reg_class = *session
            .front_thunks
            .get(&FrontCall::UserRegisterClass)
            .unwrap();
        let create_win = *session
            .front_thunks
            .get(&FrontCall::UserCreateWindow)
            .unwrap();
        let send_msg = *session
            .front_thunks
            .get(&FrontCall::UserSendMessage)
            .unwrap();
        let get_msg = *session
            .front_thunks
            .get(&FrontCall::UserGetMessage)
            .unwrap();
        let dispatch_msg = *session
            .front_thunks
            .get(&FrontCall::UserDispatchMessage)
            .unwrap();
        let post_msg = *session
            .front_thunks
            .get(&FrontCall::UserPostMessage)
            .unwrap();

        let wndproc_va = code_base + 0x400;
        let worker_va = code_base + 0x600;
        let wc_va = data_base;
        let class_name_va = data_base + 0x60;
        let hwnd_ptr = data_base + 0x80;
        let msg_va = data_base + 0x100;
        let worker_handle_ptr = data_base + 0x180;
        let send_ret_ptr = data_base + 0x190;
        let wp_log1 = data_base + 0x1a0;
        let wp_log2 = data_base + 0x1a8;
        let wp_wparam = data_base + 0x1b0;
        let wp_lparam = data_base + 0x1b8;
        let wp_count = data_base + 0x1c0;

        // WNDCLASSEXW with cbSize=80, lpfnWndProc=wndproc_va, lpszClassName=class_name_va
        let cname: Vec<u8> = "ClsA\0".encode_utf16().flat_map(u16::to_le_bytes).collect();
        session.memory.write(class_name_va, &cname).unwrap();
        write_u32(&mut session.memory, wc_va, 80).unwrap();
        write_u32(&mut session.memory, wc_va, 80).unwrap();
        write_u64(&mut session.memory, wc_va + 8, wndproc_va).unwrap();
        write_u64(&mut session.memory, wc_va + 64, class_name_va).unwrap();

        // Guest WndProc(hwnd=rcx, msg=edx, wparam=r8, lparam=r9)
        let mut wp = Vec::new();
        emit_mov_imm64(&mut wp, 10, wp_count);
        wp.extend_from_slice(&[0x4d, 0x8b, 0x1a]); // mov r11, [r10]
        wp.extend_from_slice(&[0x49, 0xff, 0x02]); // inc qword ptr [r10]
        wp.extend_from_slice(&[0x4d, 0x85, 0xdb]); // test r11, r11
        wp.extend_from_slice(&[0x75, 0x0c]); // jnz second
        emit_mov_imm64(&mut wp, 10, wp_log1);
        wp.extend_from_slice(&[0xeb, 0x0a]);
        emit_mov_imm64(&mut wp, 10, wp_log2);
        wp.extend_from_slice(&[0x41, 0x89, 0x12]); // mov [r10], edx (msg)
        emit_mov_imm64(&mut wp, 10, wp_wparam);
        wp.extend_from_slice(&[0x4d, 0x89, 0x02]); // mov [r10], r8
        emit_mov_imm64(&mut wp, 10, wp_lparam);
        wp.extend_from_slice(&[0x4d, 0x89, 0x0a]); // mov [r10], r9
        emit_mov_imm64(&mut wp, 0, 0x1234);
        wp.push(0xc3);

        // Worker thread: yield twice, post WM_USER+1 (0x0401, 0x77, 0x88), post WM_QUIT(9) to hwnd, exit
        let mut w = vec![0x48, 0x83, 0xec, 0x40];
        emit_syscall(&mut w, nt_nr("NtYieldExecution"));
        emit_syscall(&mut w, nt_nr("NtYieldExecution"));
        emit_load_reg_mem(&mut w, 1, hwnd_ptr);
        emit_mov_imm64(&mut w, 2, 0x0401);
        emit_mov_imm64(&mut w, 8, 0x77);
        emit_mov_imm64(&mut w, 9, 0x88);
        emit_mov_imm64(&mut w, 0, post_msg);
        w.extend_from_slice(&[0xff, 0xd0]); // call rax
        emit_load_reg_mem(&mut w, 1, hwnd_ptr);
        emit_mov_imm64(&mut w, 2, 0x0012); // WM_QUIT
        emit_mov_imm64(&mut w, 8, 9);
        emit_mov_imm64(&mut w, 9, 0);
        emit_mov_imm64(&mut w, 0, post_msg);
        w.extend_from_slice(&[0xff, 0xd0]);
        emit_mov_imm64(&mut w, 1, u64::MAX - 1);
        emit_mov_imm64(&mut w, 2, 0);
        emit_syscall(&mut w, nt_nr("NtTerminateThread"));

        // Main thread: RegisterClassExW, CreateWindowExW, SendMessageW, spawn worker, GetMessage/DispatchMessage loop
        let mut main = vec![0x48, 0x83, 0xec, 0x70];
        emit_mov_imm64(&mut main, 1, wc_va);
        emit_mov_imm64(&mut main, 0, reg_class);
        main.extend_from_slice(&[0xff, 0xd0]);
        // CreateWindowExW(ex=0, class=class_name_va, name=0, style=0, x=0, y=0, w=100, h=80)
        emit_mov_imm64(&mut main, 1, 0);
        emit_mov_imm64(&mut main, 2, class_name_va);
        emit_mov_imm64(&mut main, 8, 0);
        emit_mov_imm64(&mut main, 9, 0);
        for (off, val) in [(0x28u8, 0u32), (0x30, 0), (0x38, 100), (0x40, 80)] {
            main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, off]);
            main.extend_from_slice(&val.to_le_bytes());
        }
        emit_mov_imm64(&mut main, 0, create_win);
        main.extend_from_slice(&[0xff, 0xd0]);
        emit_mov_mem_rax(&mut main, hwnd_ptr);
        // SendMessage(hwnd, 0x0402, 1, 2)
        emit_load_reg_mem(&mut main, 1, hwnd_ptr);
        emit_mov_imm64(&mut main, 2, 0x0402);
        emit_mov_imm64(&mut main, 8, 1);
        emit_mov_imm64(&mut main, 9, 2);
        emit_mov_imm64(&mut main, 0, send_msg);
        main.extend_from_slice(&[0xff, 0xd0]);
        emit_mov_mem_rax(&mut main, send_ret_ptr);
        // Spawn worker
        emit_mov_imm64(&mut main, 1, worker_handle_ptr);
        emit_mov_imm64(&mut main, 2, 0x1f_ffff);
        emit_mov_imm64(&mut main, 8, 0);
        emit_mov_imm64(&mut main, 9, u64::MAX);
        emit_mov_imm64(&mut main, 10, worker_va);
        main.extend_from_slice(&[0x4c, 0x89, 0x54, 0x24, 0x28]);
        for off in [0x30u8, 0x38, 0x40, 0x48, 0x50, 0x58] {
            main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, off, 0, 0, 0, 0]);
        }
        emit_syscall(&mut main, nt_nr("NtCreateThreadEx"));
        // GetMessage loop
        let loop_off = main.len();
        emit_mov_imm64(&mut main, 1, msg_va);
        emit_mov_imm64(&mut main, 2, 0);
        emit_mov_imm64(&mut main, 8, 0);
        emit_mov_imm64(&mut main, 9, 0);
        emit_mov_imm64(&mut main, 0, get_msg);
        main.extend_from_slice(&[0xff, 0xd0]);
        main.extend_from_slice(&[0x48, 0x85, 0xc0]); // test rax, rax
        let jz_patch = main.len() + 2;
        main.extend_from_slice(&[0x0f, 0x84, 0, 0, 0, 0]); // jz done
        emit_mov_imm64(&mut main, 1, msg_va);
        emit_mov_imm64(&mut main, 0, dispatch_msg);
        main.extend_from_slice(&[0xff, 0xd0]);
        let jmp_next = main.len() + 5;
        let rel_back = (loop_off as i64 - jmp_next as i64) as i32;
        main.push(0xe9);
        main.extend_from_slice(&rel_back.to_le_bytes());
        let done_off = main.len();
        let rel_done = (done_off as i64 - (jz_patch + 4) as i64) as i32;
        main[jz_patch..jz_patch + 4].copy_from_slice(&rel_done.to_le_bytes());
        // Exit with WM_QUIT wParam (at msg_va + 16)
        emit_mov_imm64(&mut main, 1, u64::MAX);
        emit_load_reg_mem(&mut main, 2, msg_va + 16);
        emit_syscall(&mut main, nt_nr("NtTerminateProcess"));

        session.memory.write(code_base, &main).unwrap();
        session.memory.write(wndproc_va, &wp).unwrap();
        session.memory.write(worker_va, &w).unwrap();
        session
            .memory
            .protect(
                code_base,
                0x4000,
                Permissions {
                    read: true,
                    write: false,
                    execute: true,
                },
            )
            .unwrap();
        assert_eq!(session.run_unit_test(code_base, stack_base).unwrap(), 9);
        assert_eq!(read_u64(&session.memory, send_ret_ptr).unwrap(), 0x1234);
        // WM_NCCREATE (0x0081), WM_CREATE (0x0001), SendMessage (0x0402), DispatchMessage (0x0401).
        assert_eq!(read_u64(&session.memory, wp_count).unwrap(), 4);
        assert_eq!(read_u64(&session.memory, wp_log1).unwrap() as u32, 0x0081);
        assert_eq!(read_u64(&session.memory, wp_log2).unwrap() as u32, 0x0401);
        assert_eq!(read_u64(&session.memory, wp_wparam).unwrap(), 0x77);
        assert_eq!(read_u64(&session.memory, wp_lparam).unwrap(), 0x88);
    }

    // spec: EXEC-AMD64-76
    #[test]
    fn timers_and_user_message_call_dispatch() {
        let (mut session, code_base, data_base, stack_base) = m2_fixture();
        session.register_front_thunks().unwrap();
        let wndproc_va = code_base + 0x400;
        let class_name_va = data_base + 0x20;
        let wc_va = data_base + 0x40;
        let msg_va = data_base + 0x100;
        let timeout_params_va = data_base + 0x160;
        let seen_msg_va = data_base + 0x200;
        let seen_timer_va = data_base + 0x208;
        let hwnd_ptr = data_base + 0x210;
        let timer_id_ptr = data_base + 0x218;
        let kill_ret_ptr = data_base + 0x220;

        let name: Vec<u16> = "TmrCls\0".encode_utf16().collect();
        for (i, u) in name.iter().enumerate() {
            session
                .memory
                .write(class_name_va + i as u64 * 2, &u.to_le_bytes())
                .unwrap();
        }
        write_u32(&mut session.memory, wc_va, 80).unwrap();
        write_u64(&mut session.memory, wc_va + 8, wndproc_va).unwrap();
        write_u64(&mut session.memory, wc_va + 64, class_name_va).unwrap();

        let reg_class = *session
            .front_thunks
            .get(&FrontCall::UserRegisterClass)
            .unwrap();
        let create_win = *session
            .front_thunks
            .get(&FrontCall::UserCreateWindow)
            .unwrap();

        // WndProc(rcx=hwnd, rdx=msg, r8=wparam, r9=lparam):
        // if msg == 0x0113 (WM_TIMER): store wparam at seen_timer_va, return 0x77
        // else: store msg at seen_msg_va, return 0x55
        let mut wp = Vec::new();
        wp.extend_from_slice(&[0x48, 0x81, 0xfa, 0x13, 0x01, 0x00, 0x00]); // cmp rdx, 0x113
        wp.extend_from_slice(&[0x75, 0x18]); // jne other (10 + 3 + 10 + 1 = 24 bytes)
        emit_mov_imm64(&mut wp, 10, seen_timer_va);
        wp.extend_from_slice(&[0x4d, 0x89, 0x02]); // mov [r10], r8
        emit_mov_imm64(&mut wp, 0, 0x77);
        wp.push(0xc3);
        // other:
        emit_mov_imm64(&mut wp, 10, seen_msg_va);
        wp.extend_from_slice(&[0x49, 0x89, 0x12]); // mov [r10], rdx
        emit_mov_imm64(&mut wp, 0, 0x55);
        wp.push(0xc3);

        // Main thread: register class, create window, call NtUserMessageCall(SendMessageTimeout),
        // NtUserSetTimer(hwnd, 7, 10ms, 0, 0), sleep 25ms, NtUserPeekMessage + NtUserDispatchMessage,
        // NtUserKillTimer(hwnd, 7), exit 0.
        let mut main = vec![0x48, 0x83, 0xec, 0x70];
        emit_mov_imm64(&mut main, 1, wc_va);
        emit_mov_imm64(&mut main, 0, reg_class);
        main.extend_from_slice(&[0xff, 0xd0]);
        emit_mov_imm64(&mut main, 1, 0);
        emit_mov_imm64(&mut main, 2, class_name_va);
        emit_mov_imm64(&mut main, 8, 0);
        emit_mov_imm64(&mut main, 9, 0);
        for (off, val) in [(0x28u8, 0u32), (0x30, 0), (0x38, 100), (0x40, 80)] {
            main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, off]);
            main.extend_from_slice(&val.to_le_bytes());
        }
        emit_mov_imm64(&mut main, 0, create_win);
        main.extend_from_slice(&[0xff, 0xd0]);
        emit_mov_mem_rax(&mut main, hwnd_ptr);

        // NtUserMessageCall(hwnd, 0x0405, 0, 0, timeout_params_va, 0x02b3, 0)
        emit_load_reg_mem(&mut main, 1, hwnd_ptr);
        emit_mov_imm64(&mut main, 2, 0x0405);
        emit_mov_imm64(&mut main, 8, 0);
        emit_mov_imm64(&mut main, 9, 0);
        emit_mov_imm64(&mut main, 10, timeout_params_va);
        main.extend_from_slice(&[0x4c, 0x89, 0x54, 0x24, 0x28]); // arg4 = result_info
        emit_mov_imm64(&mut main, 10, 0x02b3); // NtUserSendMessageTimeout
        main.extend_from_slice(&[0x4c, 0x89, 0x54, 0x24, 0x30]); // arg5 = type
        main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x38, 0, 0, 0, 0]); // arg6 = ansi
        emit_syscall(&mut main, w32k_nr("NtUserMessageCall"));

        // NtUserSetTimer(hwnd, 7, 10, 0, 0)
        emit_load_reg_mem(&mut main, 1, hwnd_ptr);
        emit_mov_imm64(&mut main, 2, 7);
        emit_mov_imm64(&mut main, 8, 10);
        emit_mov_imm64(&mut main, 9, 0);
        main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 0, 0, 0, 0]);
        emit_syscall(&mut main, w32k_nr("NtUserSetTimer"));
        emit_mov_mem_rax(&mut main, timer_id_ptr);

        // Sleep 25ms via NtDelayExecution(0, &-250_000)
        let delay_va = data_base + 0x230;
        write_u64(&mut session.memory, delay_va, (-250_000i64) as u64).unwrap();
        emit_mov_imm64(&mut main, 1, 0);
        emit_mov_imm64(&mut main, 2, delay_va);
        emit_syscall(&mut main, nt_nr("NtDelayExecution"));

        // NtUserPeekMessage(msg_va, hwnd, 0, 0, PM_REMOVE=1)
        emit_mov_imm64(&mut main, 1, msg_va);
        emit_load_reg_mem(&mut main, 2, hwnd_ptr);
        emit_mov_imm64(&mut main, 8, 0);
        emit_mov_imm64(&mut main, 9, 0);
        main.extend_from_slice(&[0x48, 0xc7, 0x44, 0x24, 0x28, 1, 0, 0, 0]);
        emit_syscall(&mut main, w32k_nr("NtUserPeekMessage"));

        // NtUserDispatchMessage(msg_va)
        emit_mov_imm64(&mut main, 1, msg_va);
        emit_syscall(&mut main, w32k_nr("NtUserDispatchMessage"));

        // NtUserKillTimer(hwnd, 7)
        emit_load_reg_mem(&mut main, 1, hwnd_ptr);
        emit_mov_imm64(&mut main, 2, 7);
        emit_syscall(&mut main, w32k_nr("NtUserKillTimer"));
        emit_mov_mem_rax(&mut main, kill_ret_ptr);

        emit_mov_imm64(&mut main, 1, u64::MAX);
        emit_mov_imm64(&mut main, 2, 42);
        emit_syscall(&mut main, nt_nr("NtTerminateProcess"));

        session.memory.write(code_base, &main).unwrap();
        session.memory.write(wndproc_va, &wp).unwrap();
        session
            .memory
            .protect(
                code_base,
                0x4000,
                Permissions {
                    read: true,
                    write: false,
                    execute: true,
                },
            )
            .unwrap();
        assert_eq!(session.run_unit_test(code_base, stack_base).unwrap(), 42);
        assert_eq!(read_u64(&session.memory, seen_msg_va).unwrap(), 0x0405);
        assert_eq!(
            read_u64(&session.memory, timeout_params_va + 8).unwrap(),
            0x55
        );
        assert_eq!(read_u64(&session.memory, timer_id_ptr).unwrap(), 7);
        assert_eq!(read_u64(&session.memory, seen_timer_va).unwrap(), 7);
        assert_eq!(read_u64(&session.memory, kill_ret_ptr).unwrap(), 1);
        assert!(session.nt.missing.is_empty(), "{:?}", session.nt.missing);
    }

    #[test]
    fn msg_wait_and_nt_user_create_window_ex_abi_work() {
        let (mut session, code_base, data_base, stack) = m2_fixture();
        let mut state = ScalarState::new(code_base);
        state.regs[RSP] = stack - 0x28;
        let mut threads = threads::ThreadTable::new(
            state,
            session.teb,
            stack,
            stack - 0x2_0000,
            code_base,
            None,
            1,
            session.peb,
            session.teb - 0x10_0000,
            0,
            0,
        );
        let tid = threads.current().tid;

        // 1. NtUserCreateWindowEx 16-arg ABI: height at RSP + 0x48 and UNICODE_STRING class at args[1].
        let class_buf = data_base + 0x20;
        let class_us = data_base + 0x60;
        let wc_va = data_base + 0x80;
        let cname: Vec<u8> = "AbiCls\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        session.memory.write(class_buf, &cname).unwrap();
        let byte_len = (cname.len() - 2) as u16;
        session
            .memory
            .write(class_us, &byte_len.to_le_bytes())
            .unwrap();
        session
            .memory
            .write(class_us + 2, &(cname.len() as u16).to_le_bytes())
            .unwrap();
        write_u64(&mut session.memory, class_us + 8, class_buf).unwrap();
        write_u32(&mut session.memory, wc_va, 80).unwrap();
        write_u64(&mut session.memory, wc_va + 8, 0x0040_1234).unwrap();
        write_u64(&mut session.memory, wc_va + 64, class_buf).unwrap();
        session
            .fronts
            .as_mut()
            .unwrap()
            .dispatch(
                FrontCall::UserRegisterClass,
                &mut session.memory,
                &[wc_va, 0, 0, 0, 0, 0, 0, 0],
            )
            .unwrap();
        let mut st = ScalarState::new(code_base);
        st.regs[0] = u64::from(w32k_nr("NtUserCreateWindowEx"));
        st.regs[RCX] = 0; // ex_style
        st.regs[RDX] = class_us; // PUNICODE_STRING class_name
        st.regs[R8] = 0; // version
        st.regs[R9] = 0; // window_name
        st.regs[RSP] = stack - 0x80;
        write_u64(&mut session.memory, st.regs[RSP] + 0x28, 0x00cf_0000).unwrap(); // style (WS_OVERLAPPEDWINDOW, hidden)
        write_u64(&mut session.memory, st.regs[RSP] + 0x30, 10).unwrap(); // x
        write_u64(&mut session.memory, st.regs[RSP] + 0x38, 20).unwrap(); // y
        write_u64(&mut session.memory, st.regs[RSP] + 0x40, 800).unwrap(); // width
        write_u64(&mut session.memory, st.regs[RSP] + 0x48, 600).unwrap(); // height
        let hwnd = session.win32k(tid, &st).unwrap();
        assert_ne!(hwnd, 0);
        assert_eq!(
            session.fronts.as_ref().unwrap().window_proc(hwnd),
            Some(0x0040_1234)
        );
        assert_eq!(
            session.fronts.as_ref().unwrap().window_thread(hwnd),
            Some(tid)
        );
        let rect_va = data_base + 0x100;
        session
            .fronts
            .as_ref()
            .unwrap()
            .get_window_rect(&mut session.memory, hwnd, rect_va)
            .unwrap();
        let mut rect = [0u8; 16];
        session.memory.read(rect_va, &mut rect).unwrap();
        let win_w = i32::from_le_bytes(rect[8..12].try_into().unwrap())
            - i32::from_le_bytes(rect[0..4].try_into().unwrap());
        let win_h = i32::from_le_bytes(rect[12..16].try_into().unwrap())
            - i32::from_le_bytes(rect[4..8].try_into().unwrap());
        assert_eq!((win_w, win_h), (800, 600));
        session
            .fronts
            .as_ref()
            .unwrap()
            .get_client_rect(&mut session.memory, hwnd, rect_va)
            .unwrap();
        session.memory.read(rect_va, &mut rect).unwrap();
        // WS_OVERLAPPEDWINDOW frame insets: (4, 23, 4, 4) -> client 792 x 573.
        assert_eq!(i32::from_le_bytes(rect[8..12].try_into().unwrap()), 792);
        assert_eq!(i32::from_le_bytes(rect[12..16].try_into().unwrap()), 573);

        // 2. MsgWaitForMultipleObjectsEx: timeout 0 returns WAIT_TIMEOUT (0x102).
        let step = session
            .dispatch_msg_wait(&mut threads, &[0, 0, 0, 0x04ff, 0, 0, 0, 0], false)
            .unwrap();
        assert!(matches!(step, DispatchStep::Continue));
        assert_eq!(threads.current().state.regs[0], 0x102);

        // 3. Blocking MsgWaitForMultipleObjectsEx yields into WaitingMsgWait and wakes on input.
        let step = session
            .dispatch_msg_wait(&mut threads, &[0, 0, 500, 0x04ff, 0, 0, 0, 0], false)
            .unwrap();
        assert!(matches!(step, DispatchStep::Yield));
        assert!(!threads.current().is_runnable());
        session
            .fronts
            .as_mut()
            .unwrap()
            .inject_host_input(0x0201, 1, 5 | (6 << 16));
        session.poll_waiting_threads(&mut threads).unwrap();
        assert!(threads.current().is_runnable());
        assert_eq!(threads.current().state.regs[0], 0);

        // 4. Immediate MsgWaitForMultipleObjectsEx with pending message returns nCount (0).
        let step = session
            .dispatch_msg_wait(&mut threads, &[0, 0, 0, 0x04ff, 0, 0, 0, 0], false)
            .unwrap();
        assert!(matches!(step, DispatchStep::Continue));
        assert_eq!(threads.current().state.regs[0], 0);
    }

    #[test]
    fn win32k_window_geometry_abi_visibility_and_activation_work() {
        let (mut session, code_base, data_base, stack) = m2_fixture();
        let tid = 1u32;
        // NtUserCallTwoParam AdjustWindowRect (7) expands a 1280x720 client rect to outer size.
        let adj_rect_va = data_base + 0x10;
        let adj_params_va = data_base + 0x20;
        write_u32(&mut session.memory, adj_rect_va, 0).unwrap();
        write_u32(&mut session.memory, adj_rect_va + 4, 0).unwrap();
        write_u32(&mut session.memory, adj_rect_va + 8, 1280).unwrap();
        write_u32(&mut session.memory, adj_rect_va + 12, 720).unwrap();
        write_u32(&mut session.memory, adj_params_va, 0x00cf_0000).unwrap(); // WS_OVERLAPPEDWINDOW
        write_u32(&mut session.memory, adj_params_va + 4, 0x0000_0100).unwrap(); // ex_style
        write_u32(&mut session.memory, adj_params_va + 8, 0).unwrap(); // menu = FALSE
        write_u32(&mut session.memory, adj_params_va + 12, 96).unwrap(); // dpi = 96
        let mut adj = ScalarState::new(code_base);
        adj.regs[0] = u64::from(w32k_nr("NtUserCallTwoParam"));
        adj.regs[RCX] = adj_rect_va;
        adj.regs[RDX] = adj_params_va;
        adj.regs[R8] = 7; // NtUserCallTwoParam_AdjustWindowRect
        adj.regs[RSP] = stack - 0x40;
        assert_eq!(session.win32k(tid, &adj).unwrap(), 1);
        let mut adj_rect = [0u8; 16];
        session.memory.read(adj_rect_va, &mut adj_rect).unwrap();
        let outer_w = i32::from_le_bytes(adj_rect[8..12].try_into().unwrap())
            - i32::from_le_bytes(adj_rect[0..4].try_into().unwrap());
        let outer_h = i32::from_le_bytes(adj_rect[12..16].try_into().unwrap())
            - i32::from_le_bytes(adj_rect[4..8].try_into().unwrap());
        assert_eq!((outer_w, outer_h), (1288, 747));

        // GetSystemMetricsForDpi (3): SM_SWAPBUTTON (23) == 0, SM_CYCAPTION (4) == 19.
        let call_two = |session: &mut Session, a1: u64, a2: u64, code: u32| {
            let mut s = ScalarState::new(code_base);
            s.regs[0] = u64::from(w32k_nr("NtUserCallTwoParam"));
            s.regs[RCX] = a1;
            s.regs[RDX] = a2;
            s.regs[R8] = u64::from(code);
            s.regs[RSP] = stack - 0x40;
            session.win32k(tid, &s).unwrap()
        };
        assert_eq!(call_two(&mut session, 23, 96, 3), 0);
        assert_eq!(call_two(&mut session, 4, 96, 3), 19);

        let mut st = ScalarState::new(code_base);
        st.regs[0] = u64::from(w32k_nr("NtUserCreateWindowEx"));
        st.regs[RCX] = 0x0000_0100; // ex_style
        st.regs[RDX] = 0;
        st.regs[R8] = 0;
        st.regs[R9] = 0;
        st.regs[RSP] = stack - 0x80;
        write_u64(&mut session.memory, st.regs[RSP] + 0x28, 0x00cf_0000).unwrap(); // hidden
        write_u64(&mut session.memory, st.regs[RSP] + 0x30, 50).unwrap(); // x
        write_u64(&mut session.memory, st.regs[RSP] + 0x38, 80).unwrap(); // y
        write_u64(&mut session.memory, st.regs[RSP] + 0x40, outer_w as u64).unwrap(); // outer width
        write_u64(&mut session.memory, st.regs[RSP] + 0x48, outer_h as u64).unwrap(); // outer height
        let hwnd = session.win32k(tid, &st).unwrap();
        assert_ne!(hwnd, 0);

        // Foreground DirectInput acquisition checks the window's process
        // against the current TEB, even when the thread ID already matches.
        let mut owner = ScalarState::new(code_base);
        owner.gs_base = data_base;
        owner.regs[0] = u64::from(w32k_nr("NtUserCallHwndParam"));
        owner.regs[RCX] = hwnd;
        owner.regs[RDX] = data_base + 0x80;
        owner.regs[R8] = 17;
        owner.regs[RSP] = stack - 0x40;
        write_u64(&mut session.memory, data_base + 0x40, 0x44).unwrap();
        assert_eq!(session.win32k(tid, &owner).unwrap(), u64::from(tid));
        assert_eq!(
            read_u64(&session.memory, data_base + 0x80).unwrap() as u32,
            0x44
        );

        // Hidden initially -> IsWindowVisible (code 13) == 0, GWL_STYLE (-16) stored.
        let call_hwnd = |session: &mut Session, code: u32| {
            let mut s = ScalarState::new(code_base);
            s.regs[0] = u64::from(w32k_nr("NtUserCallHwnd"));
            s.regs[RCX] = hwnd;
            s.regs[RDX] = u64::from(code);
            s.regs[RSP] = stack - 0x40;
            session.win32k(tid, &s).unwrap()
        };
        assert_eq!(call_hwnd(&mut session, 13), 0);
        assert_eq!(call_hwnd(&mut session, 5), 0); // GetParent

        // ShowWindow -> visible, WS_VISIBLE set, activation messages queued.
        let mut show = ScalarState::new(code_base);
        show.regs[0] = u64::from(w32k_nr("NtUserShowWindow"));
        show.regs[RCX] = hwnd;
        show.regs[RDX] = 5; // SW_SHOW
        show.regs[RSP] = stack - 0x40;
        assert_eq!(session.win32k(tid, &show).unwrap(), 0);
        assert_eq!(call_hwnd(&mut session, 13), 1);
        assert_eq!(
            session
                .fronts
                .as_ref()
                .unwrap()
                .get_window_long_ptr(hwnd, -16),
            0x10cf_0000
        );
        assert_eq!(
            session
                .fronts
                .as_ref()
                .unwrap()
                .get_window_long_ptr(hwnd, -20),
            0x0000_0100
        );

        // NtUserCallHwndParam GetWindowRect (13) & GetClientRect (14) deref get_window_rects_params.
        let params_va = data_base + 0x40;
        let rect_va = data_base + 0x80;
        write_u64(&mut session.memory, params_va, rect_va).unwrap();
        write_u32(&mut session.memory, params_va + 8, 96).unwrap();
        let call_param = |session: &mut Session, code: u32, param: u64| {
            let mut s = ScalarState::new(code_base);
            s.regs[0] = u64::from(w32k_nr("NtUserCallHwndParam"));
            s.regs[RCX] = hwnd;
            s.regs[RDX] = param;
            s.regs[R8] = u64::from(code);
            s.regs[RSP] = stack - 0x40;
            session.win32k(tid, &s).unwrap()
        };
        assert_eq!(call_param(&mut session, 13, params_va), 1);
        let mut rect = [0u8; 16];
        session.memory.read(rect_va, &mut rect).unwrap();
        assert_eq!(i32::from_le_bytes(rect[0..4].try_into().unwrap()), 50);
        assert_eq!(i32::from_le_bytes(rect[4..8].try_into().unwrap()), 80);
        assert_eq!(i32::from_le_bytes(rect[8..12].try_into().unwrap()), 1338);
        assert_eq!(i32::from_le_bytes(rect[12..16].try_into().unwrap()), 827);

        // Round-trip: GetClientRect returns the exact 1280x720 client area.
        assert_eq!(call_param(&mut session, 14, params_va), 1);
        session.memory.read(rect_va, &mut rect).unwrap();
        assert_eq!(i32::from_le_bytes(rect[0..4].try_into().unwrap()), 0);
        assert_eq!(i32::from_le_bytes(rect[4..8].try_into().unwrap()), 0);
        assert_eq!(i32::from_le_bytes(rect[8..12].try_into().unwrap()), 1280);
        assert_eq!(i32::from_le_bytes(rect[12..16].try_into().unwrap()), 720);

        // MapWindowPoints (code 20): client origin is (50+4, 80+23) = (54, 103).
        // Client (10, 20) -> screen (64, 123).
        let map_va = data_base + 0xc0;
        let pt_va = data_base + 0x100;
        write_u32(&mut session.memory, pt_va, 10).unwrap();
        write_u32(&mut session.memory, pt_va + 4, 20).unwrap();
        write_u64(&mut session.memory, map_va, 0).unwrap(); // hwnd_to = desktop
        write_u64(&mut session.memory, map_va + 8, pt_va).unwrap();
        write_u32(&mut session.memory, map_va + 16, 1).unwrap();
        assert_eq!(call_param(&mut session, 20, map_va), (103u64 << 16) | 54u64);
        let mut pt = [0u8; 8];
        session.memory.read(pt_va, &mut pt).unwrap();
        assert_eq!(i32::from_le_bytes(pt[0..4].try_into().unwrap()), 64);
        assert_eq!(i32::from_le_bytes(pt[4..8].try_into().unwrap()), 123);

        // WindowFromPoint inside window hits hwnd.
        let mut wfp = ScalarState::new(code_base);
        wfp.regs[0] = u64::from(w32k_nr("NtUserWindowFromPoint"));
        wfp.regs[RCX] = 100;
        wfp.regs[RDX] = 120;
        wfp.regs[RSP] = stack - 0x40;
        assert_eq!(session.win32k(tid, &wfp).unwrap(), hwnd);
    }

    // spec: EXEC-AMD64-66 PROC-CLOCK-1
    #[test]
    fn time_skip_advances_published_clock_and_wakes_sleepers() {
        let memory = GuestAddressSpace::new(1);
        let nt = Nt::new(PathBuf::from("."), PathBuf::from("."));
        let mut session = Session::for_unit_test(memory, nt, 0x1000, 0x2000, 0x3000);
        session.time_skip = true;
        let before = session.nt.started.elapsed();
        let state = ScalarState::new(0);
        let mut threads = threads::ThreadTable::new(
            state,
            session.teb,
            STACK_TOP,
            STACK_TOP - 0x20_0000,
            0,
            None,
            1,
            session.peb,
            session.teb.saturating_sub(0x10_0000),
            0,
            0,
        );
        let wake_at = Instant::now() + Duration::from_millis(500);
        threads.slots[0].status = threads::ThreadStatus::Sleeping {
            until: wake_at,
            alertable: false,
        };
        assert!(session.apply_time_skip(&mut threads, wake_at));
        assert!(session.nt.started.elapsed() >= before + Duration::from_millis(400));
        assert!(matches!(
            threads.slots[0].status,
            threads::ThreadStatus::Ready
        ));
        session.time_skip = false;
        assert!(!session.ctrl_time_skip_requested());
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn frame_limit_stops_when_presented_reaches_the_budget() {
        let memory = GuestAddressSpace::new(1);
        let nt = Nt::new(PathBuf::from("."), PathBuf::from("."));
        let mut session = Session::for_unit_test(memory, nt, 0x1000, 0x2000, 0x3000);
        session.frame_limit = Some(0);
        let state = ScalarState::new(0);
        let mut threads = threads::ThreadTable::new(
            state,
            session.teb,
            STACK_TOP,
            STACK_TOP - 0x20_0000,
            0,
            None,
            1,
            session.peb,
            session.teb.saturating_sub(0x10_0000),
            0,
            0,
        );
        let stop = session
            .run_threads_until(&mut threads, None)
            .expect("frame limit is a clean stop");
        assert!(matches!(stop, RunStop::Exited(_)));
        assert_eq!(session.stop_reason, Some("frame_limit"));
    }

    // spec: EXEC-AMD64-60
    #[test]
    fn install_process_writes_identity_environment_block() {
        let mut memory = GuestAddressSpace::new_windowed(1_048_576);
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        memory.map_zeroed(0x1000, PAGE, rw).unwrap();
        let mut nt = Nt::new(PathBuf::from("."), PathBuf::from("."));
        nt.next_alloc = 0x0000_0001_0000_0000;
        let mut session = Session::for_unit_test(memory, nt, 0x10_0000, 0, 0);
        let launch = super::super::wine_nt::SpawnedProcess {
            arch: GuestArch::Amd64,
            host_path: None,
            exe_bytes: Vec::new(),
            exe_name: "app.exe".into(),
            image_path: r"C:\app.exe".into(),
            command_line: r"C:\app.exe".into(),
            current_dir: r"C:\".into(),
            environment: Some(build_environment_block(&[]).unwrap()),
        };
        session
            .install_process_with_params(0x1000, 1, 1, &launch)
            .unwrap();
        // PEB+0x20 holds ProcessParameters.
        let params = {
            let mut buf = [0u8; 8];
            session.memory.read(session.peb + 0x20, &mut buf).unwrap();
            u64::from_le_bytes(buf)
        };
        let mut env_ptr = [0u8; 8];
        session.memory.read(params + 0x80, &mut env_ptr).unwrap();
        let env_base = u64::from_le_bytes(env_ptr);
        let mut env_size = [0u8; 8];
        session.memory.read(params + 0x3f0, &mut env_size).unwrap();
        let len = usize::try_from(u64::from_le_bytes(env_size)).unwrap();
        let mut block = vec![0u8; len];
        session.memory.read(env_base, &mut block).unwrap();
        let pairs = parse_environment_block(&block);
        assert!(
            pairs
                .iter()
                .any(|(n, v)| n == "COMPUTERNAME" && v == env::COMPUTER_NAME)
        );
        assert!(
            pairs
                .iter()
                .any(|(n, v)| n == "USERNAME" && v == env::USER_NAME)
        );
    }

    // spec: EXEC-AMD64-73
    #[test]
    fn present_front_call_yields_cooperative_turn() {
        let mut memory = GuestAddressSpace::new(4096);
        let rw = Permissions {
            read: true,
            write: true,
            execute: false,
        };
        let stack = 0x7fff_0010_0000u64;
        memory.map_zeroed(stack - 0x2_0000, 0x2_0000, rw).unwrap();
        let nt = Nt::new(PathBuf::from("."), PathBuf::from("."));
        let mut session = Session::for_unit_test(memory, nt, 0x10_0000, 0x2000, 0x1000);
        session.fronts =
            Some(Fronts::new(&mut session.memory, 0x20_0000, 0x10_0000, HashMap::new()).unwrap());
        let mut state = ScalarState::new(0x1000);
        state.regs[RSP] = stack - 0x28;
        write_u64(&mut session.memory, state.regs[RSP], 0x2000).unwrap();
        let mut threads = threads::ThreadTable::new(
            state,
            session.teb,
            stack,
            stack - 0x2_0000,
            0x1000,
            None,
            1,
            session.peb,
            session.teb.saturating_sub(0x10_0000),
            0,
            0,
        );
        let step = session
            .dispatch(Thunk::Front(FrontCall::DevPresent), &mut threads)
            .unwrap();
        assert!(matches!(step, DispatchStep::Yield));
    }
}
