//! Interactive debugger service (`--debug` or `ADV_DEBUG=1`), read by
//! `tools/debug/hitode_debug.py`.
//!
//! A local socket answers one request per line, `<id> <command> [args]`,
//! with one JSON line `{"id", "ok", "text"}`. Commands that read only what
//! this module records (timeline, marks, samples, snapshots) are answered on
//! the socket thread, so they work while the guest is wedged. Commands that
//! read guest state wait for the execution loop's next boundary and report a
//! timeout instead of blocking. Nothing here changes guest execution.
//!
//! A frame gap of at least [`STALL_US`] that the execution thread spent
//! mostly in guest steps takes a snapshot by itself once [`STALL_SETTLE_US`]
//! has passed, so a felt stall is kept without the hotkey. Gaps spent
//! waiting are not: engines that present only on change leave those on
//! every still screen.
use crate::window::WakeEvent;
use adv_runtime::{Cpu, DebugTarget};
use std::collections::{HashMap, VecDeque};
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

mod profile;

/// Start before guest translation so samples can name every generated unit.
pub(crate) fn start(
    options: &crate::Options,
    windowed: bool,
    wake: WakeEvent,
    #[cfg(any(host_view, feature = "gpu"))] display: Option<Arc<crate::display::Shared>>,
) -> Option<Debugger> {
    requested(options.debug)
        .then(|| {
            Debugger::start(
                crate::debug_info(options, windowed),
                &options.data_dir,
                wake,
                #[cfg(any(host_view, feature = "gpu"))]
                display,
            )
        })
        .and_then(|result| {
            result
                .map_err(|error| eprintln!("warning: debugger unavailable: {error}"))
                .ok()
        })
}

/// Host return addresses a sample lists above its PC.
const CALLERS: usize = profile::FRAMES - 1;
/// Guest instructions a snapshot describes by form and code size.
const HOT_INSTRUCTIONS: usize = 60;
/// How long a socket request waits for a guest boundary.
#[cfg(unix)]
const BOUNDARY_TIMEOUT: Duration = Duration::from_secs(5);
/// Frames the timeline keeps: ten minutes at 60 fps.
const TIMELINE_CAPACITY: usize = 36_000;
/// What a snapshot looks back over.
const SNAPSHOT_WINDOW_US: u64 = 30_000_000;
const SNAPSHOTS_KEPT: usize = 8;
/// A busy frame gap at least this long snapshots itself.
const STALL_US: u64 = 250_000;
/// How long after a stall its snapshot waits, so the window shows the
/// frames after it and nearby stalls share one snapshot.
const STALL_SETTLE_US: u64 = 2_000_000;
/// Stall snapshots one session writes at most.
const STALL_SNAPSHOTS: usize = 32;
/// Host functions where a sampled execution thread is waiting, not working.
const IDLE: &[&str] = &[
    "poll",
    "mach_msg2_trap",
    "mach_msg_trap",
    "__psynch_cvwait",
    "__psynch_mutexwait",
    "__workq_kernreturn",
    "kevent",
    "kevent_id",
    "semaphore_wait_trap",
    "semaphore_timedwait_trap",
    "__semwait_signal",
    "__ulock_wait",
    "__ulock_wait2",
    "__select",
    "__pselect",
    "nanosleep",
    "usleep",
];

pub(crate) fn unix_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

/// Whether the session should serve a debugger.
pub(crate) fn requested(option: bool) -> bool {
    option || std::env::var_os("ADV_DEBUG").is_some_and(|value| value != "0") || android_property()
}

/// Android apps take no environment from adb, so `adb shell setprop
/// debug.hitode.debug 1` asks the next session for a debugger.
#[cfg(target_os = "android")]
fn android_property() -> bool {
    let mut value = [0 as libc::c_char; libc::PROP_VALUE_MAX as usize];
    // SAFETY: the buffer holds PROP_VALUE_MAX bytes, as the call requires.
    let length =
        unsafe { libc::__system_property_get(c"debug.hitode.debug".as_ptr(), value.as_mut_ptr()) };
    length > 0 && value[0] != b'0' as libc::c_char
}

#[cfg(not(target_os = "android"))]
fn android_property() -> bool {
    false
}

/// The folder holding one socket per debuggable session.
pub(crate) fn socket_dir() -> PathBuf {
    std::env::temp_dir().join("hitode-debug")
}

#[derive(Clone, Copy)]
struct FrameRow {
    unix_us: u64,
    frame: u64,
    /// Execution-thread time in guest steps since the previous frame.
    busy_us: u64,
    host_calls: u64,
    native_entries: u64,
    interpreter_entries: u64,
}

struct Request {
    line: String,
    reply: mpsc::Sender<Result<String, String>>,
}

struct Shared {
    #[cfg(any(host_view, feature = "gpu"))]
    display: Option<Arc<crate::display::Shared>>,
    info: String,
    suspension: AtomicU32,
    timeline: Mutex<VecDeque<FrameRow>>,
    retirement: Mutex<VecDeque<(u64, [u64; 5])>>,
    marks: Mutex<Vec<(u64, String)>>,
    snapshots: Mutex<VecDeque<(String, String)>>,
    profiler: Arc<profile::Profiler>,
    #[cfg_attr(not(unix), allow(dead_code))]
    requests: Mutex<mpsc::Sender<Request>>,
    #[cfg_attr(not(unix), allow(dead_code))]
    wake: WakeEvent,
    stopped: AtomicBool,
}

pub(crate) struct Debugger {
    shared: Arc<Shared>,
    receiver: mpsc::Receiver<Request>,
    socket: PathBuf,
    snapshot_dir: PathBuf,
    busy_us: u64,
    last: FrameRow,
    slow_baseline: HashMap<(u32, u32), [u64; 3]>,
    /// Slow-path counts at the previous snapshot.
    snapshot_baseline: HashMap<(u32, u32), [u64; 3]>,
    boundary_baseline: HashMap<(u32, usize), adv_runtime::NativeBodyCount>,
    boundary_snapshot_baseline: HashMap<(u32, usize), adv_runtime::NativeBodyCount>,
    #[cfg(any(host_view, feature = "gpu"))]
    d3d9_baseline: HashMap<u32, adv_runtime::D3d9Counters>,
    /// The longest busy gap waiting for its snapshot, and when it ended.
    stall: Option<(u64, u64)>,
    stall_snapshots: usize,
    /// Whether `observe on` routes every host call through the recorded
    /// path, which also stops direct bodies and computation (EXEC-CALL-1).
    observing: bool,
}

impl Debugger {
    /// Starts serving on the calling thread, which must be the execution thread.
    pub(crate) fn start(
        info: String,
        data_dir: &Path,
        wake: WakeEvent,
        #[cfg(any(host_view, feature = "gpu"))] display: Option<Arc<crate::display::Shared>>,
    ) -> Result<Self, String> {
        #[cfg(target_arch = "aarch64")]
        adv_runtime::jit_map_enable();
        let (sender, receiver) = mpsc::channel();
        let shared = Arc::new(Shared {
            #[cfg(any(host_view, feature = "gpu"))]
            display,
            info: format!("{info}\n{}", host_image()),
            suspension: AtomicU32::new(0),
            timeline: Mutex::new(VecDeque::with_capacity(1024)),
            retirement: Mutex::default(),
            marks: Mutex::default(),
            snapshots: Mutex::default(),
            profiler: profile::Profiler::start_on_current_thread(),
            requests: Mutex::new(sender),
            wake,
            stopped: AtomicBool::new(false),
        });
        let directory = socket_dir();
        // Debuggers a process starts within one microsecond, as parallel
        // tests do, differ in their sequence number.
        static STARTED: AtomicU32 = AtomicU32::new(0);
        let socket = directory.join(format!(
            "{}-{}-{}.sock",
            std::process::id(),
            unix_us(),
            STARTED.fetch_add(1, Ordering::Relaxed)
        ));
        listen(&directory, &socket, shared.clone())?;
        #[cfg(target_os = "android")]
        eprintln!("debug: serving the abstract socket hitode-debug");
        #[cfg(not(target_os = "android"))]
        eprintln!("debug: serving {}", socket.display());
        Ok(Self {
            shared,
            receiver,
            socket,
            snapshot_dir: data_dir.join("debug"),
            busy_us: 0,
            last: FrameRow {
                unix_us: unix_us(),
                frame: 0,
                busy_us: 0,
                host_calls: 0,
                native_entries: 0,
                interpreter_entries: 0,
            },
            boundary_baseline: HashMap::new(),
            boundary_snapshot_baseline: HashMap::new(),
            #[cfg(any(host_view, feature = "gpu"))]
            d3d9_baseline: HashMap::new(),
            slow_baseline: HashMap::new(),
            snapshot_baseline: HashMap::new(),
            stall: None,
            stall_snapshots: 0,
            observing: false,
        })
    }

    /// Keep lifecycle reasons observable even while the guest cannot answer.
    #[cfg(host_view)]
    pub(crate) fn suspension(&self, state: &crate::Suspension, frozen: bool) {
        let flags =
            u32::from(state.paused) | (u32::from(state.sleeping) << 1) | (u32::from(frozen) << 2);
        self.shared.suspension.store(flags, Ordering::Relaxed);
    }

    /// Answers queued guest-state requests at this boundary.
    pub(crate) fn serve(&mut self, runtime: &impl DebugTarget<Backend = Cpu>) {
        while let Ok(request) = self.receiver.try_recv() {
            let result = self.execute(&request.line, runtime);
            let _ = request.reply.send(result);
        }
        if let Some((gap_us, ended)) = self.stall
            && unix_us() >= ended + STALL_SETTLE_US
        {
            self.stall = None;
            self.stall_snapshots += 1;
            let label = format!("stall-{}ms", gap_us / 1000);
            mark(&self.shared, label.clone());
            match self.snapshot(&label, runtime) {
                Ok(name) => eprintln!("debug: snapshot {name}"),
                Err(error) => eprintln!("debug: snapshot failed: {error}"),
            }
        }
    }

    /// Accounts one guest step and records a timeline row per new frame.
    pub(crate) fn after_step(
        &mut self,
        step: Duration,
        presented: u64,
        runtime: &impl DebugTarget<Backend = Cpu>,
    ) {
        self.busy_us += step.as_micros() as u64;
        let [
            host_calls,
            native_entries,
            interpreter_entries,
            translated,
            apply,
            interpret,
            interpreter,
            rep_elements,
        ] = runtime.debug_counters();
        let at = unix_us();
        {
            let mut retirement = self
                .shared
                .retirement
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if retirement.len() == TIMELINE_CAPACITY {
                retirement.pop_front();
            }
            retirement.push_back((
                at,
                [translated, apply, interpret, interpreter, rep_elements],
            ));
        }
        if presented == self.last.frame {
            return;
        }
        let row = FrameRow {
            unix_us: at,
            frame: presented,
            busy_us: std::mem::take(&mut self.busy_us),
            host_calls,
            native_entries,
            interpreter_entries,
        };
        let delta = FrameRow {
            host_calls: row.host_calls - self.last.host_calls.min(row.host_calls),
            native_entries: row.native_entries - self.last.native_entries.min(row.native_entries),
            interpreter_entries: row.interpreter_entries
                - self.last.interpreter_entries.min(row.interpreter_entries),
            ..row
        };
        let gap_us = row.unix_us.saturating_sub(self.last.unix_us);
        // The wait for the first frame is loading, not a stall.
        if self.last.frame != 0
            && gap_us >= STALL_US
            && delta.busy_us * 2 >= gap_us
            && self.stall_snapshots < STALL_SNAPSHOTS
        {
            let longest = self.stall.map_or(0, |(gap, _)| gap).max(gap_us);
            self.stall = Some((longest, row.unix_us));
        }
        self.last = row;
        let mut timeline = self
            .shared
            .timeline
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if timeline.len() == TIMELINE_CAPACITY {
            timeline.pop_front();
        }
        timeline.push_back(delta);
    }

    /// Alt+Shift+F12: mark the moment and keep a snapshot of it.
    pub(crate) fn hotkey(&mut self, runtime: &impl DebugTarget<Backend = Cpu>) {
        mark(&self.shared, "hotkey".into());
        match self.snapshot("hotkey", runtime) {
            Ok(name) => eprintln!("debug: snapshot {name}"),
            Err(error) => eprintln!("debug: snapshot failed: {error}"),
        }
    }

    fn execute(
        &mut self,
        line: &str,
        runtime: &impl DebugTarget<Backend = Cpu>,
    ) -> Result<String, String> {
        let mut words = line.split_whitespace();
        let command = words.next().unwrap_or_default();
        let args: Vec<&str> = words.collect();
        match command {
            "threads" => Ok(threads(runtime)),
            "stack" => {
                let context = number(args.first().ok_or("stack requires CONTEXT")?)?;
                let frames = args.get(1).map_or(Ok(32), |n| number(n))?;
                runtime.stack_scan(context, frames as usize)
            }
            "observe" => {
                match args.first() {
                    Some(&"on") => self.observing = true,
                    Some(&"off") => self.observing = false,
                    None => {}
                    Some(_) => return Err("observe [on|off]".into()),
                }
                adv_runtime::native_observe_host_calls(self.observing);
                Ok(format!(
                    "host-call observation {}",
                    if self.observing { "on" } else { "off" }
                ))
            }
            "calls" => {
                let count = args.first().map_or(Ok(64), |n| number(n))?;
                Ok(self.observed(runtime.calls_report(count as usize)))
            }
            "gaps" => Ok(runtime.api_gaps_report()),
            "modules" => Ok(runtime.modules_report()),
            "mem" => {
                let address = number(args.first().ok_or("mem requires ADDRESS [LENGTH]")?)?;
                runtime.memory_dump(address, args.get(1).map_or(Ok(64), |n| number(n))?)
            }
            "dis" => {
                let address = number(args.first().ok_or("dis requires ADDRESS [COUNT]")?)?;
                runtime.disassemble(address, args.get(1).map_or(Ok(16), |n| number(n))? as usize)
            }
            "slow" => Ok(self.slow(runtime, args.first() == Some(&"reset"))),
            "boundary" => {
                let table = self.boundary(runtime, args.first() == Some(&"reset"));
                Ok(self.observed(table))
            }
            #[cfg(any(host_view, feature = "gpu"))]
            "d3d9" => Ok(self.d3d9(
                runtime,
                args.first() == Some(&"reset"),
                args.first() == Some(&"frame"),
                args.get(1) == Some(&"2"),
            )),
            "report" => Ok(runtime.report()),
            "snap" => {
                let label = args.first().copied().unwrap_or("manual");
                let name = self.snapshot(label, runtime)?;
                let snapshots = self
                    .shared
                    .snapshots
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                Ok(snapshots
                    .back()
                    .map(|(_, text)| text.clone())
                    .unwrap_or_default())
                .map(|text| format!("{name}\n{text}"))
            }
            _ => Err(format!("unknown command {command:?}; try help")),
        }
    }

    /// Slow-path runs by EIP since the last `slow reset`, busiest first.
    /// Calls and native body work are recorded only while observing, which
    /// would change the execution being measured.
    fn observed(&self, report: String) -> String {
        if self.observing {
            report
        } else {
            format!(
                "host-call observation is off; `observe on` records calls and body work\n{report}"
            )
        }
    }

    fn slow(&mut self, runtime: &impl DebugTarget<Backend = Cpu>, reset: bool) -> String {
        #[cfg(target_arch = "aarch64")]
        {
            let executor = runtime.machine().cpu.executor();
            let sites = executor.slow_path_sites();
            let pid = runtime.machine().sys.pid;
            if reset {
                self.slow_baseline.retain(|&(owner, _), _| owner != pid);
                self.slow_baseline
                    .extend(sites.into_iter().map(|(eip, counts)| ((pid, eip), counts)));
                return "slow-path counts reset".into();
            }
            let mut rows: Vec<_> = sites
                .into_iter()
                .map(|(eip, counts)| {
                    let base = self
                        .slow_baseline
                        .get(&(pid, eip))
                        .copied()
                        .unwrap_or_default();
                    (eip, [0, 1, 2].map(|i| counts[i].saturating_sub(base[i])))
                })
                .filter(|(_, counts)| counts.iter().sum::<u64>() > 0)
                .collect();
            rows.sort_by_key(|(_, counts)| std::cmp::Reverse(counts.iter().sum::<u64>()));
            let mut text =
                vec!["   total interpreted  faulted   helper  eip        place / form".to_owned()];
            for (eip, [interpreted, faulted, helper]) in rows.into_iter().take(40) {
                text.push(format!(
                    "{:>8} {interpreted:>11} {faulted:>8} {helper:>8}  {eip:#010x} {} {:?}",
                    interpreted + faulted + helper,
                    runtime.guest_place(eip),
                    executor.instruction_form(eip)
                ));
            }
            text.join("\n")
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let _ = (runtime, reset, &self.slow_baseline);
            "slow-path sites are recorded by the a64 backend only".into()
        }
    }

    /// Native body host work since the last reset for this process.
    fn boundary(&mut self, runtime: &impl DebugTarget<Backend = Cpu>, reset: bool) -> String {
        let machine = runtime.machine();
        let pid = machine.sys.pid;
        let Some(boundary) = machine.ext.try_get::<adv_runtime::NativeBoundary>() else {
            return "no native body calls".into();
        };
        if reset {
            self.boundary_baseline.retain(|&(owner, _), _| owner != pid);
            self.boundary_baseline.extend(
                boundary
                    .bodies
                    .iter()
                    .copied()
                    .enumerate()
                    .map(|(i, row)| ((pid, i), row)),
            );
            return "native boundary counts reset".into();
        }
        boundary_text(boundary, pid, &self.boundary_baseline)
    }

    /// D3D9 presents since the last `d3d9 reset`: why whole surfaces changed,
    /// how many executed clipped, and the flushes that ended frames early.
    #[cfg(any(host_view, feature = "gpu"))]
    fn d3d9(
        &mut self,
        runtime: &impl DebugTarget<Backend = Cpu>,
        reset: bool,
        frame: bool,
        pair: bool,
    ) -> String {
        let machine = runtime.machine();
        let pid = machine.sys.pid;
        let Some(now) = adv_runtime::d3d9_counters(&machine.ext) else {
            return "no D3D9 device".into();
        };
        if reset {
            self.d3d9_baseline.insert(pid, now);
            return "D3D9 counts reset".into();
        }
        if frame {
            return adv_runtime::d3d9_frame(pair).unwrap_or_else(|| {
                if pair {
                    "capturing the next two whole frames; run `d3d9 frame 2` again".into()
                } else {
                    "capturing the next whole frame; run `d3d9 frame` again".into()
                }
            });
        }
        let base = self.d3d9_baseline.get(&pid).copied().unwrap_or_default();
        let since = |now: &[u64], base: &[u64]| -> Vec<u64> {
            now.iter().zip(base).map(|(n, b)| n - b).collect()
        };
        let whole = since(&now.whole, &base.whole);
        let flushes = since(&now.flushes, &base.flushes);
        let clipped = now.clipped_executions - base.clipped_executions;
        let full = now.full_executions - base.full_executions;
        let area = (now.clipped_area_sum - base.clipped_area_sum) / (clipped + full).max(1) as f64;
        let presents = flushes[0].max(1);
        let frames = (now.presents - base.presents).max(1) as f64;
        format!(
            "executions: clipped {clipped}, full {full}, mean area {area:.3}; repeated frames {}\n\
             per frame: commands {:.1}, GPU draws {:.1}, uncoalesced draws {:.1}, fast path {:.1}, general path {:.1}\n\
             readback: {} bytes, {:.0} bytes per frame\n\
             per present: submissions {:.1}, pixels {:.0}, vertices {:.0}, repeated vertices {:.0}\n\
             backbuffer per present: delta {:.0} px, E {:.0} px, E\\delta {:.0} px\n\
             chains run whole: intermediate read {}, late demand {}\n\
             whole changes: content flush {}, presentation {}, copy {}, analysis {}\n\
             flushes: present {}, readback {}, lock {}, dc {}, reset {}, release {}, limit {}, wait {}, handoff {}",
            now.eliminated_frames - base.eliminated_frames,
            (now.recorded_commands - base.recorded_commands) as f64 / frames,
            (now.gpu_draws - base.gpu_draws) as f64 / frames,
            (now.uncoalesced_gpu_draws - base.uncoalesced_gpu_draws) as f64 / frames,
            (now.fast_path_draws - base.fast_path_draws) as f64 / frames,
            (now.general_path_draws - base.general_path_draws) as f64 / frames,
            now.readback_bytes - base.readback_bytes,
            (now.readback_bytes - base.readback_bytes) as f64 / frames,
            (now.submissions - base.submissions) as f64 / presents as f64,
            (now.submitted_pixels - base.submitted_pixels) as f64 / presents as f64,
            (now.submitted_vertices - base.submitted_vertices) as f64 / presents as f64,
            (now.repeated_vertices - base.repeated_vertices) as f64 / presents as f64,
            (now.changed_pixels - base.changed_pixels) as f64 / presents as f64,
            (now.executed_pixels - base.executed_pixels) as f64 / presents as f64,
            (now.extra_pixels - base.extra_pixels) as f64 / presents as f64,
            now.intermediate_promotions - base.intermediate_promotions,
            now.promotions - base.promotions,
            whole[0],
            whole[1],
            whole[2],
            whole[3],
            flushes[0],
            flushes[1],
            flushes[2],
            flushes[3],
            flushes[4],
            flushes[5],
            flushes[6],
            flushes[7],
            flushes[8],
        )
    }

    /// Writes and keeps a snapshot; returns its name.
    fn snapshot(
        &mut self,
        label: &str,
        runtime: &impl DebugTarget<Backend = Cpu>,
    ) -> Result<String, String> {
        let now = unix_us();
        let since = now.saturating_sub(SNAPSHOT_WINDOW_US);
        let label: String = label
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .take(32)
            .collect();
        let name = format!("snap-{}-{label}", now / 1000);
        let mut text = String::new();
        // The execution thread is stopped while a snapshot is written, so
        // its cost is logged by section.
        let mut timing = Vec::new();
        let mut clock = std::time::Instant::now();
        let mut section = |title: &str, body: String| {
            text.push_str(&format!("== {title}\n{body}\n\n"));
            timing.push(format!(
                "{} {}ms",
                title.split(' ').next().unwrap_or(title),
                clock.elapsed().as_millis()
            ));
            clock = std::time::Instant::now();
        };
        section("info", self.shared.info.clone());
        section("marks", marks_text(&self.shared, 0));
        section("timeline (last 30 s)", timeline_text(&self.shared, since));
        section(
            "retirement (last 30 s)",
            retirement_text(&self.shared, since),
        );
        section(
            "profile (last 30 s)",
            profile_summary(&self.shared, since, runtime),
        );
        section("samples (last 30 s)", samples_text(&self.shared, since));
        section(
            "hot instructions (last 30 s)",
            hot_text(&self.shared, since, runtime),
        );
        section("threads", threads(runtime));
        section("calls", self.observed(runtime.calls_report(256)));
        section("gaps", runtime.api_gaps_report());
        let reset = std::mem::take(&mut self.slow_baseline);
        self.slow_baseline = std::mem::take(&mut self.snapshot_baseline);
        section(
            "slow paths (since previous snapshot)",
            self.slow(runtime, false),
        );
        let previous = std::mem::take(&mut self.slow_baseline);
        section("slow paths (whole session)", self.slow(runtime, false));
        self.slow_baseline = previous;
        self.slow(runtime, true);
        self.snapshot_baseline = std::mem::replace(&mut self.slow_baseline, reset);
        let reset = std::mem::take(&mut self.boundary_baseline);
        self.boundary_baseline = std::mem::take(&mut self.boundary_snapshot_baseline);
        section(
            "boundary (since previous snapshot)",
            self.boundary(runtime, false),
        );
        let previous = std::mem::take(&mut self.boundary_baseline);
        section("boundary (whole session)", self.boundary(runtime, false));
        self.boundary_baseline = previous;
        self.boundary(runtime, true);
        self.boundary_snapshot_baseline = std::mem::replace(&mut self.boundary_baseline, reset);
        section("modules", runtime.modules_report());
        section("report", runtime.report());
        eprintln!(
            "debug: snapshot {name} took {}ms: {}",
            (unix_us() - now) / 1000,
            timing.join(", ")
        );
        std::fs::create_dir_all(&self.snapshot_dir).map_err(|e| e.to_string())?;
        let path = self.snapshot_dir.join(format!("{name}.txt"));
        std::fs::write(&path, &text).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut snapshots = self
            .shared
            .snapshots
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if snapshots.len() == SNAPSHOTS_KEPT {
            snapshots.pop_front();
        }
        snapshots.push_back((name.clone(), text));
        Ok(name)
    }
}

impl Drop for Debugger {
    fn drop(&mut self) {
        adv_runtime::native_observe_host_calls(false);
        self.shared.stopped.store(true, Ordering::Release);
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn boundary_text(
    boundary: &adv_runtime::NativeBoundary,
    pid: u32,
    baseline: &HashMap<(u32, usize), adv_runtime::NativeBodyCount>,
) -> String {
    let mut rows: Vec<_> = boundary
        .bodies
        .iter()
        .copied()
        .enumerate()
        .map(|(i, row)| row.since(baseline.get(&(pid, i)).copied().unwrap_or_default()))
        .filter(|row| row.calls != 0)
        .collect();
    let timed = rows.iter().any(|row| row.timed_calls != 0);
    rows.sort_by_key(|row| {
        std::cmp::Reverse(if timed {
            row.nanos
        } else {
            row.access.read_bytes + row.access.written_bytes
        })
    });
    let mut text =
        vec!["  calls declines       ms read/(write+1) shared fallbacks tlb-miss body".to_owned()];
    for row in rows.into_iter().take(30) {
        let time = if row.timed_calls == 0 {
            "-".into()
        } else {
            format!("{:.3}", row.nanos as f64 / 1e6)
        };
        let access = row.access;
        text.push(format!(
            "{:>7} {:>8} {time:>8} {:>14.2} {:>6} {:>9} {:>8} {}",
            row.calls,
            row.declines,
            access.read_bytes as f64 / (access.written_bytes as f64 + 1.0),
            access.shared_copies,
            access.fallbacks,
            access.tlb_misses,
            row.name
        ));
    }
    text.push("tail calls (oldest first)".into());
    for tail in boundary.tails() {
        if tail.call > baseline.get(&(pid, tail.body)).map_or(0, |row| row.calls) {
            text.push(format!(
                "{} args={:08x?} {:.1}us {:?}",
                tail.name,
                tail.arguments,
                tail.duration.as_secs_f64() * 1e6,
                tail.access
            ));
        }
    }
    text.join("\n")
}

fn number(text: &str) -> Result<u32, String> {
    match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => text.parse(),
    }
    .map_err(|_| format!("invalid number {text:?}"))
}

fn threads(runtime: &impl DebugTarget<Backend = Cpu>) -> String {
    let mut text = runtime.contexts_report();
    for context in runtime
        .machine()
        .sys
        .contexts
        .iter()
        .filter(|c| !c.is_done())
    {
        if let Ok(stack) = runtime.stack_scan(context.id, 12) {
            text.push_str(&format!("\n{stack}"));
        }
    }
    text
}

fn mark(shared: &Shared, label: String) {
    shared
        .marks
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push((unix_us(), label));
}

fn marks_text(shared: &Shared, since: u64) -> String {
    let marks = shared.marks.lock().unwrap_or_else(|p| p.into_inner());
    marks
        .iter()
        .filter(|(at, _)| *at >= since)
        .map(|(at, label)| format!("{at}\t{label}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn retirement_text(shared: &Shared, since: u64) -> String {
    let rows = shared.retirement.lock().unwrap_or_else(|p| p.into_inner());
    let mut text =
        vec!["unix_us\ttranslated\tapply\tinterpret\tinterpreter\trep_elements".to_owned()];
    text.extend(
        rows.iter()
            .filter(|(at, _)| *at >= since)
            .map(|(at, counts)| {
                format!(
                    "{at}\t{}\t{}\t{}\t{}\t{}",
                    counts[0], counts[1], counts[2], counts[3], counts[4]
                )
            }),
    );
    text.join("\n")
}

fn timeline_text(shared: &Shared, since: u64) -> String {
    let timeline = shared.timeline.lock().unwrap_or_else(|p| p.into_inner());
    let start = timeline.partition_point(|row| row.unix_us < since);
    let mut text =
        vec!["unix_us\tframe\tbusy_us\thost_calls\tnative_entries\tinterpreter_entries".to_owned()];
    text.extend(timeline.range(start..).map(|row| {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            row.unix_us,
            row.frame,
            row.busy_us,
            row.host_calls,
            row.native_entries,
            row.interpreter_entries
        )
    }));
    text.join("\n")
}

/// What one sample was doing: in generated code, in a host function called
/// from generated code, in other host code, or waiting.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Kind {
    Guest,
    HostFromGuest,
    Host,
    Idle,
}

struct Classified {
    unix_us: u64,
    kind: Kind,
    /// Guest unit start of the innermost generated-code frame.
    eip: Option<u32>,
    /// The guest instruction there, and what its code was doing: a part of
    /// the unit, `host` below it, or the shared stub the sample was in.
    inst: Option<u32>,
    part: String,
    /// Innermost host frame, if the sample was in host code.
    host: Option<usize>,
}

/// A host address inside translated code: the unit, the guest instruction
/// when the unit recorded marks, and the code part.
#[derive(Clone, Copy)]
struct Spot {
    unit: u32,
    eip: Option<u32>,
    part: &'static str,
}

#[cfg(target_arch = "aarch64")]
fn locate(pc: usize, at_ns: u128) -> Option<Spot> {
    adv_runtime::jit_map_locate(pc, at_ns).map(|location| Spot {
        unit: location.unit,
        eip: location.eip,
        part: part_name(location.part),
    })
}

#[cfg(not(target_arch = "aarch64"))]
fn locate(_: usize, _: u128) -> Option<Spot> {
    None
}

#[cfg(target_arch = "aarch64")]
fn stub(pc: usize) -> Option<&'static str> {
    adv_runtime::jit_map_stub(pc)
}

#[cfg(not(target_arch = "aarch64"))]
fn stub(_: usize) -> Option<&'static str> {
    None
}

#[cfg(target_arch = "aarch64")]
fn part_name(part: adv_runtime::JitPart) -> &'static str {
    match part {
        adv_runtime::JitPart::Body => "body",
        adv_runtime::JitPart::Rep => "rep-elements",
        adv_runtime::JitPart::Cold => "cold",
        adv_runtime::JitPart::X87Entry => "x87-entry",
        adv_runtime::JitPart::X87Publish => "x87-publish",
        adv_runtime::JitPart::X87Wide => "x87-wide",
        adv_runtime::JitPart::FpStatus => "fp-status",
        adv_runtime::JitPart::SimdPublish => "simd-publish",
        adv_runtime::JitPart::SimdLoad => "simd-load",
        adv_runtime::JitPart::SimdGuard => "simd-guard",
    }
}

fn classify(sample: &profile::Sample) -> Classified {
    if sample.depth == 0 {
        return Classified {
            unix_us: sample.unix_us,
            kind: Kind::Idle,
            eip: None,
            inst: None,
            part: "-".into(),
            host: None,
        };
    }
    let frames = &sample.frames[..usize::from(sample.depth)];
    let at_ns = u128::from(sample.unix_us) * 1000;
    let pc = frames.first().copied().unwrap_or_default();
    let outer = || {
        frames
            .iter()
            .skip(1)
            .find_map(|&frame| locate(frame, at_ns))
    };
    if let Some(location) = locate(pc, at_ns) {
        return Classified {
            unix_us: sample.unix_us,
            kind: Kind::Guest,
            eip: Some(location.unit),
            inst: location.eip,
            part: location.part.into(),
            host: None,
        };
    }
    if let Some(name) = stub(pc) {
        let caller = outer();
        return Classified {
            unix_us: sample.unix_us,
            kind: Kind::Guest,
            eip: caller.map(|location| location.unit),
            inst: caller.and_then(|location| location.eip),
            part: format!("stub:{name}"),
            host: None,
        };
    }
    let caller = outer();
    let kind = match caller {
        Some(_) => Kind::HostFromGuest,
        None if symbol(pc).is_some_and(|(_, name)| IDLE.contains(&name.as_str())) => Kind::Idle,
        None => Kind::Host,
    };
    Classified {
        unix_us: sample.unix_us,
        kind,
        eip: caller.map(|location| location.unit),
        inst: caller.and_then(|location| location.eip),
        part: if caller.is_some() {
            "host".into()
        } else {
            "-".into()
        },
        host: Some(pc),
    }
}

/// Image file name and dynamic symbol for a host address. Symbols of the
/// runner itself are usually not dynamic, so the client symbolizes those,
/// and its addresses skip `dladdr`, which scans its whole symbol table and
/// would stall the execution thread writing a snapshot.
fn symbol(pc: usize) -> Option<(String, String)> {
    #[cfg(target_vendor = "apple")]
    if let Some(&(base, end, ref name)) = runner_text()
        && (base..end).contains(&pc)
    {
        return Some((name.clone(), String::new()));
    }
    #[cfg(unix)]
    {
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        // SAFETY: dladdr only reads loader tables; `pc` need not be valid.
        if unsafe { libc::dladdr(pc as *const libc::c_void, &mut info) } == 0 {
            return None;
        }
        let text = |p: *const libc::c_char| {
            if p.is_null() {
                String::new()
            } else {
                unsafe { std::ffi::CStr::from_ptr(p) }
                    .to_string_lossy()
                    .into_owned()
            }
        };
        let image = text(info.dli_fname);
        let image = image.rsplit('/').next().unwrap_or_default().to_owned();
        Some((image, text(info.dli_sname)))
    }
    #[cfg(not(unix))]
    {
        let _ = pc;
        None
    }
}

/// The runner's `__TEXT` range and file name.
#[cfg(target_vendor = "apple")]
fn runner_text() -> Option<&'static (usize, usize, String)> {
    // The leading fields of `mach_header_64` and `segment_command_64`.
    #[repr(C)]
    struct Header {
        magic: u32,
        cputype: i32,
        cpusubtype: i32,
        filetype: u32,
        ncmds: u32,
        sizeofcmds: u32,
        flags: u32,
        reserved: u32,
    }
    #[repr(C)]
    struct Segment {
        cmd: u32,
        cmdsize: u32,
        segname: [u8; 16],
        vmaddr: u64,
        vmsize: u64,
    }
    const LC_SEGMENT_64: u32 = 0x19;
    static TEXT: std::sync::OnceLock<Option<(usize, usize, String)>> = std::sync::OnceLock::new();
    TEXT.get_or_init(|| {
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        // SAFETY: dladdr only reads loader tables.
        if unsafe { libc::dladdr(runner_text as *const libc::c_void, &mut info) } == 0
            || info.dli_fbase.is_null()
        {
            return None;
        }
        let header = info.dli_fbase as *const Header;
        let path = unsafe { std::ffi::CStr::from_ptr(info.dli_fname) }.to_string_lossy();
        let file = path.rsplit('/').next().unwrap_or_default().to_owned();
        // SAFETY: dli_fbase is the loaded Mach-O header of this image, and
        // its load commands follow it.
        unsafe {
            let mut command = header.add(1) as *const u8;
            for _ in 0..(*header).ncmds {
                let segment = command as *const Segment;
                if (*segment).cmd == LC_SEGMENT_64 && (*segment).segname.starts_with(b"__TEXT\0") {
                    // The header sits at the start of __TEXT.
                    let base = header as usize;
                    return Some((base, base + (*segment).vmsize as usize, file));
                }
                command = command.add((*segment).cmdsize as usize);
            }
        }
        None
    })
    .as_ref()
}

/// `host_image=PATH` and `host_base=ADDRESS` of the runner, so a client can
/// symbolize samples after the process has ended.
fn host_image() -> String {
    #[cfg(unix)]
    {
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        // SAFETY: dladdr only reads loader tables.
        if unsafe { libc::dladdr(host_image as *const libc::c_void, &mut info) } != 0
            && !info.dli_fname.is_null()
        {
            let path = unsafe { std::ffi::CStr::from_ptr(info.dli_fname) }.to_string_lossy();
            return format!(
                "host_image={path}\nhost_base={:#x}",
                info.dli_fbase as usize
            );
        }
    }
    String::new()
}

fn samples_text(shared: &Shared, since: u64) -> String {
    let mut text = vec![
        "unix_us\tkind\teip\tinst\tpart\tpc\timage\tsymbol\tcallers\tstubs\towner_part".to_owned(),
    ];
    let hex = |eip: Option<u32>| eip.map_or_else(|| "-".into(), |eip| format!("{eip:#010x}"));
    for sample in shared.profiler.since(since) {
        let row = classify(&sample);
        let (image, name) = row.host.and_then(symbol).unwrap_or_default();
        // A host sample's LR and the return addresses above it: leaf
        // functions such as memcpy are named by who called them.
        let callers = match row.host {
            Some(_) => sample.frames[1..usize::from(sample.depth).min(CALLERS + 1)]
                .iter()
                .map(|frame| format!("{frame:#x}"))
                .collect::<Vec<_>>()
                .join(","),
            None => "-".into(),
        };
        let stubs = sample.frames[..usize::from(sample.depth)]
            .iter()
            .filter_map(|&pc| stub(pc))
            .collect::<Vec<_>>()
            .join(",");
        let owner_part = sample.frames[..usize::from(sample.depth)]
            .iter()
            .find_map(|&pc| locate(pc, u128::from(sample.unix_us) * 1000))
            .map_or("-", |location| location.part);
        text.push(format!(
            "{}\t{:?}\t{}\t{}\t{}\t{}\t{image}\t{name}\t{callers}\t{stubs}\t{owner_part}",
            row.unix_us,
            row.kind,
            hex(row.eip),
            hex(row.inst),
            row.part,
            // The sampled PC, also in generated code, which the JIT map
            // files resolve to the unit's form.
            sample.frames[..usize::from(sample.depth)]
                .first()
                .map_or_else(|| "-".into(), |pc| format!("{pc:#x}")),
        ));
    }
    text.join("\n")
}

/// The guest instructions most samples were in: their form, samples by
/// part of their code, and host code bytes by part in the newest unit, so
/// a client can group scattered instructions by mechanism.
fn hot_text(shared: &Shared, since: u64, runtime: &impl DebugTarget<Backend = Cpu>) -> String {
    const PARTS: [&str; 11] = [
        "body",
        "cold",
        "x87-entry",
        "x87-publish",
        "x87-wide",
        "fp-status",
        "simd-publish",
        "simd-load",
        "simd-guard",
        "host",
        "stub",
    ];
    let mut counts: HashMap<u32, [usize; 11]> = HashMap::new();
    for sample in shared.profiler.since(since).iter().map(classify) {
        let Some(inst) = sample.inst else { continue };
        let part = if sample.part == "rep-elements" {
            "body"
        } else if sample.part.starts_with("stub:") {
            "stub"
        } else {
            sample.part.as_str()
        };
        if let Some(at) = PARTS.iter().position(|&name| name == part) {
            counts.entry(inst).or_default()[at] += 1;
        }
    }
    let mut rows: Vec<_> = counts.into_iter().collect();
    rows.sort_by_key(|&(eip, parts)| (std::cmp::Reverse(parts.iter().sum::<usize>()), eip));
    let mut text = vec![format!(
        "samples\teip\tplace\tform\t{}\t{}",
        PARTS.join("\t"),
        ["body", "cold", "x87-entry", "x87-publish"]
            .map(|part| format!("{part}_bytes"))
            .join("\t")
    )];
    if !runtime.profile_process_known() {
        return text.join("\n");
    }
    for (eip, parts) in rows.into_iter().take(HOT_INSTRUCTIONS) {
        #[cfg(target_arch = "aarch64")]
        let (form, bytes) = {
            let sizes = adv_runtime::jit_map_code_of(eip);
            let form = runtime
                .machine()
                .cpu
                .executor()
                .instruction_form(eip)
                .map_or_else(|| "-".into(), |code| format!("{code:?}"));
            let bytes = [
                adv_runtime::JitPart::Body,
                adv_runtime::JitPart::Cold,
                adv_runtime::JitPart::X87Entry,
                adv_runtime::JitPart::X87Publish,
            ]
            .map(|part| {
                sizes
                    .iter()
                    .find(|&&(at, _)| at == part)
                    .map_or(0, |&(_, bytes)| bytes)
                    .to_string()
            });
            (form, bytes)
        };
        #[cfg(not(target_arch = "aarch64"))]
        let (form, bytes) = (String::from("-"), ["0"; 4].map(String::from));
        text.push(format!(
            "{}\t{eip:#010x}\t{}\t{form}\t{}\t{}",
            parts.iter().sum::<usize>(),
            runtime.profile_place(eip),
            parts.map(|n| n.to_string()).join("\t"),
            bytes.join("\t"),
        ));
    }
    text.join("\n")
}

fn profile_summary(
    shared: &Shared,
    since: u64,
    runtime: &impl DebugTarget<Backend = Cpu>,
) -> String {
    let samples: Vec<_> = shared.profiler.since(since).iter().map(classify).collect();
    if samples.is_empty() {
        return format!("no samples (sampler at {} Hz)", shared.profiler.hz());
    }
    let mut kinds: HashMap<Kind, usize> = HashMap::new();
    let mut units: HashMap<u32, usize> = HashMap::new();
    let mut insts: HashMap<(Option<u32>, &str), usize> = HashMap::new();
    let mut hosts: HashMap<String, usize> = HashMap::new();
    for sample in &samples {
        *kinds.entry(sample.kind).or_default() += 1;
        if let Some(eip) = sample.eip {
            *units.entry(eip).or_default() += 1;
        }
        if sample.eip.is_some() || sample.part.starts_with("stub:") {
            *insts.entry((sample.inst, &sample.part)).or_default() += 1;
        }
        if let (Some(pc), Kind::Host | Kind::HostFromGuest) = (sample.host, sample.kind) {
            let (image, name) = symbol(pc).unwrap_or_default();
            *hosts.entry(format!("{image}!{name}")).or_default() += 1;
        }
    }
    let total = samples.len();
    let share = |n: usize| 100.0 * n as f64 / total as f64;
    let mut text = vec![format!(
        "{total} samples: guest {:.1}%, host from guest {:.1}%, host {:.1}%, idle {:.1}%",
        share(kinds.get(&Kind::Guest).copied().unwrap_or_default()),
        share(kinds.get(&Kind::HostFromGuest).copied().unwrap_or_default()),
        share(kinds.get(&Kind::Host).copied().unwrap_or_default()),
        share(kinds.get(&Kind::Idle).copied().unwrap_or_default()),
    )];
    let mut units: Vec<_> = units.into_iter().collect();
    units.sort_by_key(|&(eip, n)| (std::cmp::Reverse(n), eip));
    text.push("guest units (start EIP):".into());
    for (eip, n) in units.into_iter().take(25) {
        text.push(format!(
            "  {n:>6} {:5.1}% {eip:#010x} {}",
            share(n),
            runtime.profile_place(eip)
        ));
    }
    let mut insts: Vec<_> = insts.into_iter().collect();
    insts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    text.push("guest instructions and the part of their code:".into());
    for ((eip, part), n) in insts.into_iter().take(25) {
        let place = eip.map_or_else(|| "-".into(), |eip| runtime.profile_place(eip));
        text.push(format!(
            "  {n:>6} {:5.1}% {:>10} {part:<12} {place}",
            share(n),
            eip.map_or_else(|| "-".into(), |eip| format!("{eip:#010x}")),
        ));
    }
    let mut hosts: Vec<_> = hosts.into_iter().collect();
    hosts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    text.push("host functions (dynamic symbols; the runner's own need the client):".into());
    for (name, n) in hosts.into_iter().take(15) {
        text.push(format!("  {n:>6} {:5.1}% {name}", share(n)));
    }
    text.join("\n")
}

fn damage_argument(args: &[&str]) -> Result<bool, String> {
    match args {
        ["on"] => Ok(true),
        ["off"] => Ok(false),
        _ => Err("damage on|off".into()),
    }
}

/// Answers what this module records without the execution thread.
#[cfg(unix)]
fn immediate(shared: &Shared, command: &str, args: &[&str]) -> Option<Result<String, String>> {
    let seconds_back = |default: u64| {
        let seconds = args
            .first()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(default);
        unix_us().saturating_sub(seconds * 1_000_000)
    };
    Some(match command {
        "damage" => damage_argument(args).and_then(|enabled| {
            #[cfg(any(host_view, feature = "gpu"))]
            {
                shared
                    .display
                    .as_ref()
                    .ok_or("no native display")?
                    .damage(enabled);
                Ok(format!("damage {}", if enabled { "on" } else { "off" }))
            }
            #[cfg(not(any(host_view, feature = "gpu")))]
            {
                let _ = enabled;
                Err("no native display".into())
            }
        }),
        "ping" => Ok("pong".into()),
        "help" => Ok(HELP.into()),
        "info" => {
            let flags = shared.suspension.load(Ordering::Relaxed);
            let last = shared
                .timeline
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .back()
                .copied();
            let retired = shared
                .retirement
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .back()
                .copied();
            let (step, [translated, apply, interpret, interpreter, rep_elements]) =
                retired.unwrap_or_default();
            Ok(format!(
                concat!(
                    "{}\nsampler_hz={}\nframes={}\nunix_us={}\nlast_frame_us={}",
                    "\npaused={}\nsleeping={}\nfrozen={}\nlast_step_us={}",
                    "\ntranslated={}\napply={}\ninterpret={}\ninterpreter={}\nrep_elements={}"
                ),
                shared.info,
                shared.profiler.hz(),
                last.map_or(0, |row| row.frame),
                unix_us(),
                last.map_or(0, |row| row.unix_us),
                flags & 1 != 0,
                flags & 2 != 0,
                flags & 4 != 0,
                step,
                translated,
                apply,
                interpret,
                interpreter,
                rep_elements
            ))
        }
        "timeline" => Ok(timeline_text(shared, seconds_back(30))),
        "retirement" => Ok(retirement_text(shared, seconds_back(30))),
        "marks" => Ok(marks_text(shared, 0)),
        "mark" => {
            let label = if args.is_empty() {
                "mark".into()
            } else {
                args.join(" ")
            };
            mark(shared, label);
            Ok("marked".into())
        }
        "samples" => Ok(samples_text(shared, seconds_back(30))),
        "profile" => match args.first().copied() {
            None => Ok(format!("sampler at {} Hz", shared.profiler.hz())),
            Some(_) if !shared.profiler.supported => {
                Err("the in-process sampler supports arm64 hosts only".into())
            }
            Some("off") => {
                shared.profiler.set_hz(0);
                Ok("sampler off".into())
            }
            Some(rate) => rate
                .parse::<u32>()
                .map(|hz| {
                    shared.profiler.set_hz(hz);
                    format!("sampler at {} Hz", shared.profiler.hz())
                })
                .map_err(|_| "profile [off|HZ]".into()),
        },
        "snaps" => Ok(shared
            .snapshots
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>()
            .join("\n")),
        "pull" => {
            let snapshots = shared.snapshots.lock().unwrap_or_else(|p| p.into_inner());
            let wanted = args.first().copied().unwrap_or("");
            snapshots
                .iter()
                .rev()
                .find(|(name, _)| wanted.is_empty() || name == wanted)
                .map(|(name, text)| format!("{name}\n{text}"))
                .ok_or_else(|| format!("no snapshot {wanted:?}"))
        }
        _ => return None,
    })
}

#[cfg(unix)]
const HELP: &str = "\
answered at once: damage on|off, ping, help, info, timeline [SECONDS], retirement [SECONDS], marks, mark [LABEL],
  samples [SECONDS], profile [off|HZ], snaps, pull [NAME]
at a guest boundary: observe [on|off], threads, stack CONTEXT [FRAMES], calls [COUNT], gaps,
  modules, mem ADDRESS [LENGTH], dis ADDRESS [COUNT], slow [reset], boundary [reset], d3d9 [reset|frame [2]],
  report, snap [LABEL]
client reports: tl, prof, speed [SECONDS] [--range A:B | --marks A:B | --frame N], analyze, watch";

#[cfg(unix)]
#[cfg_attr(target_os = "android", allow(unused_variables))]
fn listen(directory: &Path, socket: &Path, shared: Arc<Shared>) -> Result<(), String> {
    use std::os::unix::net::UnixListener;
    // Android's private data directory is closed to adb, so the socket has
    // an abstract name that `adb forward tcp:0 localabstract:hitode-debug`
    // reaches.
    #[cfg(target_os = "android")]
    let listener = {
        use std::os::android::net::SocketAddrExt;
        let address = std::os::unix::net::SocketAddr::from_abstract_name(ANDROID_SOCKET)
            .map_err(|e| e.to_string())?;
        UnixListener::bind_addr(&address).map_err(|e| format!("@hitode-debug: {e}"))?
    };
    #[cfg(not(target_os = "android"))]
    let listener = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(directory).map_err(|e| format!("{}: {e}", directory.display()))?;
        let _ = std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700));
        UnixListener::bind(socket).map_err(|e| format!("{}: {e}", socket.display()))?
    };
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    std::thread::Builder::new()
        .name("adv-debug-listen".into())
        .spawn(move || {
            while !shared.stopped.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        #[cfg(target_os = "android")]
                        if !adb_peer(&stream) {
                            continue;
                        }
                        let shared = shared.clone();
                        let _ = stream.set_nonblocking(false);
                        let _ = std::thread::Builder::new()
                            .name("adv-debug-client".into())
                            .spawn(move || connection(stream, &shared));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(100)),
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(not(unix))]
fn listen(_: &Path, _: &Path, _: Arc<Shared>) -> Result<(), String> {
    Err("the debugger socket needs a Unix host".into())
}

#[cfg(target_os = "android")]
const ANDROID_SOCKET: &[u8] = b"hitode-debug";

/// An abstract socket has no filesystem permissions. Only accept adb (shell or root).
#[cfg(target_os = "android")]
fn adb_peer(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let mut peer = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the buffer can hold a ucred and SO_PEERCRED fills it on success.
    unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            peer.as_mut_ptr().cast(),
            &mut len,
        ) == 0
            && matches!(peer.assume_init().uid, 0 | 2000)
    }
}

#[cfg(unix)]
fn connection(stream: std::os::unix::net::UnixStream, shared: &Shared) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    for line in BufReader::new(stream).lines() {
        let Ok(line) = line else {
            return;
        };
        let line = line.trim();
        let (id, rest) = line.split_once(' ').unwrap_or((line, ""));
        let result = answer(shared, rest.trim());
        let (ok, text) = match result {
            Ok(text) => (true, text),
            Err(text) => (false, text),
        };
        let reply = format!(
            "{{\"id\":{},\"ok\":{ok},\"text\":{}}}\n",
            crate::json(id),
            crate::json(&text)
        );
        if writer.write_all(reply.as_bytes()).is_err() || shared.stopped.load(Ordering::Acquire) {
            return;
        }
    }
}

#[cfg(unix)]
fn answer(shared: &Shared, line: &str) -> Result<String, String> {
    let mut words = line.split_whitespace();
    let command = words.next().unwrap_or_default();
    let args: Vec<&str> = words.collect();
    if let Some(result) = immediate(shared, command, &args) {
        return result;
    }
    let (reply, response) = mpsc::channel();
    let request = Request {
        line: line.to_owned(),
        reply,
    };
    let sent = shared
        .requests
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .send(request);
    if sent.is_err() {
        return Err("the session has ended".into());
    }
    shared.wake.notify();
    let started = Instant::now();
    response.recv_timeout(BOUNDARY_TIMEOUT).unwrap_or_else(|_| {
        Err(format!(
            "no guest boundary within {} ms: the execution thread is busy in one step or stuck \
             in host code; `samples 5` shows where",
            started.elapsed().as_millis()
        ))
    })
}

#[cfg(test)]
mod tests {
    #[test]
    // spec: HOST-VIEW-12
    fn damage_command_accepts_only_one_on_or_off_argument() {
        assert_eq!(super::damage_argument(&["on"]), Ok(true));
        assert_eq!(super::damage_argument(&["off"]), Ok(false));
        for args in [vec![], vec!["ON"], vec!["1"], vec!["on", "off"]] {
            assert_eq!(super::damage_argument(&args), Err("damage on|off".into()));
        }
    }

    use super::*;

    #[test]
    fn numbers_take_hex_and_decimal() {
        assert_eq!(number("0x401000"), Ok(0x401000));
        assert_eq!(number("12"), Ok(12));
        assert!(number("zz").is_err());
    }
}

#[cfg(all(test, unix))]
mod boundary_tests {
    use super::*;
    struct Empty;
    impl adv_machine::Resolver for Empty {
        fn host_fn(&self, _: &str, _: &str) -> Option<adv_machine::HostFn> {
            None
        }
        fn provides(&self, _: &str) -> bool {
            false
        }
    }
    struct Target(adv_machine::Machine<Cpu>);
    impl DebugTarget for Target {
        type Backend = Cpu;
        fn machine(&self) -> &adv_machine::Machine<Cpu> {
            &self.0
        }
        fn guest_place(&self, _: u32) -> String {
            String::new()
        }
        fn modules_report(&self) -> String {
            String::new()
        }
        fn image_ranges(&self) -> Result<Vec<(u32, u32)>, String> {
            Ok(Vec::new())
        }
        fn contexts_report(&self) -> String {
            String::new()
        }
        fn api_gaps_report(&self) -> String {
            String::new()
        }
        fn report(&self) -> String {
            String::new()
        }
    }
    // spec: EXEC-CALL-1
    #[test]
    fn serving_keeps_execution_until_observation_is_asked() {
        let target = Target(
            adv_machine::Machine::new(
                Cpu::new(adv_machine::layout::PARK_ADDR, false).unwrap(),
                Empty,
                adv_machine::Clock::virtual_time(),
            )
            .unwrap(),
        );
        let root = std::env::temp_dir().join(format!("adv-observe-debug-{}", std::process::id()));
        let mut debugger = Debugger::start(
            "observe test".into(),
            &root,
            WakeEvent::new().unwrap(),
            #[cfg(any(host_view, feature = "gpu"))]
            None,
        )
        .unwrap();
        assert_eq!(target.0.sys.diagnostics(), 0);
        assert!(
            debugger
                .execute("calls", &target)
                .unwrap()
                .contains("observation is off")
        );
        debugger.execute("observe on", &target).unwrap();
        assert_ne!(target.0.sys.diagnostics(), 0);
        assert!(
            !debugger
                .execute("calls", &target)
                .unwrap()
                .contains("observation is off")
        );
        debugger.execute("observe off", &target).unwrap();
        assert_eq!(target.0.sys.diagnostics(), 0);
        debugger.execute("observe on", &target).unwrap();
        drop(debugger);
        assert_eq!(target.0.sys.diagnostics(), 0);
        let _ = std::fs::remove_dir_all(root);
    }

    // spec: NAT-BODY-15
    #[test]
    fn boundary_command_ranks_resets_and_snapshots() {
        let mut target = Target(
            adv_machine::Machine::new(
                Cpu::new(adv_machine::layout::PARK_ADDR, false).unwrap(),
                Empty,
                adv_machine::Clock::virtual_time(),
            )
            .unwrap(),
        );
        let boundary = target.0.ext.get_or_default::<adv_runtime::NativeBoundary>();
        boundary.bodies[0].name = "small";
        boundary.bodies[0].calls = 2;
        boundary.bodies[0].access.read_bytes = 16;
        boundary.bodies[1].name = "large";
        boundary.bodies[1].calls = 4;
        boundary.bodies[1].declines = 1;
        boundary.bodies[1].access.read_bytes = 1024;
        let text = boundary_text(boundary, target.0.sys.pid, &HashMap::new());
        assert!(text.find("large").unwrap() < text.find("small").unwrap());
        assert!(text.contains("16.00"));
        boundary.bodies[0].timed_calls = 2;
        boundary.bodies[0].nanos = 2_000_000;
        boundary.bodies[1].timed_calls = 4;
        boundary.bodies[1].nanos = 1_000_000;
        let text = boundary_text(boundary, target.0.sys.pid, &HashMap::new());
        assert!(text.find("small").unwrap() < text.find("large").unwrap());
        let root = std::env::temp_dir().join(format!("adv-boundary-debug-{}", std::process::id()));
        let mut debugger = Debugger::start(
            "boundary test".into(),
            &root,
            WakeEvent::new().unwrap(),
            #[cfg(any(host_view, feature = "gpu"))]
            None,
        )
        .unwrap();
        assert!(
            debugger
                .execute("boundary reset", &target)
                .unwrap()
                .contains("reset")
        );
        assert!(
            !debugger
                .execute("boundary", &target)
                .unwrap()
                .contains("small")
        );
        target.0.ext.get_mut::<adv_runtime::NativeBoundary>().bodies[0].calls += 1;
        assert!(
            debugger
                .execute("boundary", &target)
                .unwrap()
                .contains("small")
        );
        debugger.snapshot("boundary", &target).unwrap();
        {
            let snapshots = debugger.shared.snapshots.lock().unwrap();
            let text = &snapshots.back().unwrap().1;
            assert!(text.contains("== boundary (since previous snapshot)"));
            assert!(text.contains("== boundary (whole session)"));
            assert!(text.contains("small"));
        }
        assert!(
            debugger
                .execute("boundary", &target)
                .unwrap()
                .contains("small"),
            "snapshot preserves command baseline"
        );
        drop(debugger);
        std::fs::remove_dir_all(root).unwrap();
    }
}
