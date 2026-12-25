# Investigation

This page says where local run output goes and which existing tool to reach for first. Each tool documents its options and output in its docstring or header comment. [building.md](building.md) covers building and tests.

## Local output

Runs and analysis stay under the ignored `target/` folder, one folder per topic and run:

```
target/investigations/<topic>/<run>/
target/scratch/<agent>/          # one-off scripts and intermediate files
```

- Each run folder records the full command line and environment, the SHA-256 of the binary under test and the SHA-256 of the entry EXE: `play_session.py` writes them to `session.json`, and other runs keep a `cmd.txt`.
- Run a copy of the runner from the run or topic folder's `bin/`, with the FFmpeg libraries of a dynamic media build, so a rebuild elsewhere cannot replace it between or during runs. `play_session.py --pin-runner` does this.
- Give each run its own `--data-dir`. Copy saves or settings from a seed folder with `play_session.py --seed-data`. Runs never share an overlay or write to the game folder.
- Record the OS, host page size, engine and build with each result. Evidence from QEMU, cross builds, real hardware and self-written fixtures is not interchangeable.
- Refer to games only through `$ADV_SAMPLES`. Traces, screenshots, dumps, disassembly, guest code bytes and guest instruction addresses stay local. Only statistics and conclusions go into the repository.
- An analysis needed a second time becomes a tool under `tools/`, with a docstring describing its use, input and output, and a test.

## Tools by symptom

### Startup and compatibility

| Symptom | First | Then |
|---|---|---|
| Startup hangs, error box, early exit | `sample_matrix.py --wine <dist> --only <id> --trace`, then the first failure in the report | `trace_hresult.py` summarizes failed HRESULTs. |
| Smoke test after a personality change | `sample_matrix.py --wine <dist> --quick` over `tools/performance/startup-smoke.json`, then `matrix_gate.py --require-frames --frame-tolerance 1` | One game per engine for 10 seconds. A run with zero frames or a new structural warning is a regression. |
| Wrong behavior after some interaction | Explore to that step in a `hitode_control.py` session, then replay its `schedule.jsonl` with `play_session.py` | `--trace` keeps `api.trace`. The control command `memory ADDR LEN` reads guest memory. |
| Wrong picture | A `checkpoint` or `capture` | `--gpu-software` compares adapters, and `trace_hresult.py` shows rendering failures. |

For a black DirectShow or Windows Media picture, the final `--report` includes count-only `native_media` diagnostics. WMV sample-request calls, polls, waits, invalid arguments, no-stream and no-data results distinguish an absent request from a request waiting for media. Decoded video frame counts, DirectShow publication counts, layer updates and the last visible layer geometry distinguish decode, delivery and composition boundaries. The report does not include media bytes or frame pixels.

The WMV `reader_events` array retains up to 512 numeric tuples `[reader, event, first, second]`. Event codes are 0 for open and stream count, 1 for stream number and media kind (audio 1, video 2), 2 for stream-to-output mapping, 3 for output format count, 5 for selected stream and selection value, 6 for stream and compressed-read mode, 8 for close and stream count, 9 for a stream's selected and compressed state at close, 10 for the format index (high 32 bits) and stream number (low 32 bits) followed by packed rate/channel or width/height from `GetOutputFormat`, and 11 for the guest return address and process context at `Close`. `reader_event_drops` counts events beyond the cap. Address values remain in local run reports.

The WMV report also counts `IStream` seek and read calls, failures, bytes, empty reads, and read loops that reached their terminal read. These counters retain no stream data.

Authored fixtures and generators for one area:

| Symptom | First | Then |
|---|---|---|
| Android APK page compatibility | `tools/android/check-apk.py <apk>` | Standard-library ELF LOAD and stored ZIP data alignment checks for 16 KiB pages. Tests: `python -m unittest discover -s tools/android -p test_check_apk.py`. |
| Upscaling shader regeneration | `tools/upscaling/generate.py <slangc>` | Pinned upstream shaders → WGSL, quantized layer fusion, cooperative matrix RGB convolutions and texture lifetimes; no game inputs. Tests: `python -m unittest discover -s tools/upscaling`. |

### CPU and JIT

| Symptom | First | Then |
|---|---|---|
| Suspected CPU semantics | The same path with `--backend interpreter`; when the interpreter cannot reach the failing point in reasonable time, `ADV_JIT_VERIFY=1` (or `strict`) with the JIT | Bisect with `--no-region-linking`, `--sync-compilation`, `--no-tiering` and `--compile speed`, then write a Unicorn differential test. |
| Suspicious x87 results | `ADV_JIT_X87_HELPER_ONLY=1` | A result that differs from the helper means native emission is wrong. |
| Local instruction or return stack problems in the interpreter | `--backend interpreter` with the `ADV_INTERP_TRACE_*` variables below | Combine with the `StackTop` and `Candidate` fields of raw interrupts. |
| Synthetic Tier 0 baseline | `cargo run -p adv-cpu-core --release --example tier0_baseline -- --seconds 2` | Authored integer/string/x87/MMX/indirect-call loops, retired-instruction checks and JSON throughput; no game samples. |
| CPU suite and strict judgement | `acceptance.py [--strict] <logs>` in `tools/cpu` | On AArch64, `arm64-check.sh <ref>` runs the suite once and judges it both ways. |
| Execution cliffs and tier verification counts | `tools/survey/cliffs.py <report.json> ...` | Groups plain and verify runs and uses only each run's final report. |
| AArch64 execution cost | `engine_bench` example in `adv-cpu` | Compares the interpreter and the platform engine through `Backend` only, in ns per guest instruction. |
| Poll word and interrupt latency | `safepoint_bench` example in `adv-cpu` | `ADV_SAFEPOINT_BENCH_TIER` selects Tier 0 or 2. |
| Which observed code static discovery covers | `tools/performance/static_coverage.py` | Labeled wall-clock sample coverage, not a complete PC set. |

### Performance

| Symptom | First | Then |
|---|---|---|
| Uneven animation intervals, slow Ctrl skip, long first start | `play_session.py --wine <dist> --binary <runner> --exe <exe> --schedule <schedule> --output <run> --frame-budget` | Summarizes presentation runs, load boundaries and Ctrl commits per second. `--frame-budget` reads the clock twice per host call, so leave it off when timing startup. |
| Slow, stuttering or slow skipping in a game | The attribution workflow below | |
| Comparing two builds on a busy machine | `frame_host.py <schedule> --from-s A --to-s B --one-period` on a `--schedule-profile` trace (macOS) | Owner-thread host instructions per guest frame do not depend on load, core type or frequency. Compare instructions, not time. |
| Heap allocation cost | `heap_service` example in `adv-os` | `large` and `metadata` select other workloads. |
| Slow D3D9 system memory texture upload | `benchmark_update_texture` in `adv-dx`, run with `--ignored` | Semantic tests sit beside it. |
| Wait precision | `wait_precision` example in `adv-sync` | `--no-time-skip` checks the Ctrl policy. |
| AArch64 host CPU attribution | `ADV_PERF_MAP_DIR=<run>` with simpleperf, then `tools/performance/arm64_hotspots.py` | Off by default and anonymous. Without kernel access, kernel time is not measured. |
| Android CPU suite and execution experiments | `tools/android/run-cpu-tests.ps1 -AllTests` or `-ExecutionExperiments` | Use `-WhatIf` or `-BuildOnly` without a device. |
| Android scene summaries | `tools/android/summarize-baseline.py` | Checks that scene, binary and configuration match. |

### Devices and Windows ABI

| Symptom | First | Then |
|---|---|---|
| Sound | `ADV_AUDIO_TRACE=<file>`, with `ADV_AUDIO_DUMP_DIR=<dir>` | `play_session.py --capture-audio` and `analyze_audio_capture.py` |
| Text and fonts | `ADV_TEXT_DIAGNOSTICS=1` | `ADV_FONT_PROFILE` |
| mmio and RIFF reads | `ADV_MMIO_TRACE=<file>` | |
| Fixed core exports, ordinals and API set forwarders | `tools/abi/system_exports.py` | Reads PE export and namespace metadata only. |
| SDK ordinal import identity | `tools/abi/import_ordinals.py --check` | |

The local `--report` audio section counts `CreateSoundBuffer` failures by reason. Its `pcm` section holds the session mixer's counters: queued and started PCM, flushes, ends and removals, and `missing_stream_frames` and `missing_output_frames` for PCM a stream lacked when the device needed it.

### Traces

- `--trace` writes one line per call: `ctx  frame  module!name  args  ret`, separated by tabs. It changes timing, so it is never used for timing.
- A process or thread exit that does not return adds a `# terminal` comment with the original binding, exit code, entry stack and resume point.
- `# cpu_fault` records a real CPU fault before personality exception handling. It does not mean the fault went unhandled. Interrupts use `# raw_interrupt`. Addresses stay out of shared reports.
- The debugger's `d3d9 frame` lists command keys and read versions. Its `forward` lines show where command matching or sampled inputs enlarged each generation's damage. Use `d3d9 frame 2` to compare consecutive frames.

**Bounded interpreter observation.** With `--backend interpreter` on the AArch64 engine, set `ADV_INTERP_TRACE_DIR` to an existing folder under `target` and `ADV_INTERP_TRACE_RANGES` to comma-separated half-open `<start>..<end>` PC ranges.

- `ADV_INTERP_TRACE_MAX` defaults to 4096 (1 to 100000), and `ADV_INTERP_TRACE_STACK_WORDS` to 4 (0 to 8). `ADV_INTERP_TRACE_START` delays observation until a PC.
- Each executor writes `interpreter-*.jsonl` with the opcode name, integer registers and flags before and after, stack words, the step and the stop reason. It holds no code bytes.
- `ADV_INTERP_TRACE_WATCH_DWORD` watches one address. The recorded PCs narrow down the writing block; they do not name the exact instruction.
- `ADV_INTERP_TRACE_OPERANDS=1` adds explicit register, immediate and memory operand values of up to 8 bytes.
- Observation never changes guest memory or exception behavior. Output stays local.

**Tier verification.** `ADV_JIT_VERIFY=1` interprets the first native entries before running them natively and counts the comparisons in the report's `tier_verification`; `strict` stops at the first mismatch. The a64 engine checks the first runs from each entry PC by their retired instruction count. Mismatch reports carry guest addresses and stay local.

## Development sessions

Use `python3 tools/dev.py` from the checkout (`python tools/dev.py` on Windows).
Each worktree keeps its selection
and one active session under `target/dev/`. Changing `use` affects the next
launch. Concurrent launches return `session_busy` while the first is starting.
Each run gets a directory in `target/investigations/dev/`. Keep it
local, including screenshots, text, logs and paths. Wine can write in the
original game folder even with a separate prefix.

```sh
python3 tools/dev.py doctor
python3 tools/dev.py use mac --game NAME
python3 tools/dev.py up --headless
python3 tools/dev.py wait frames 5 --timeout 15
python3 tools/dev.py ctl windows
python3 tools/dev.py rec
python3 tools/dev.py ctl key enter
python3 tools/dev.py live --count 5
python3 tools/dev.py stop
python3 tools/dev.py shot
python3 tools/dev.py triage slow --seconds 5
python3 tools/dev.py down
```

- **Mac** uses a name from the smoke configuration or `use mac --exe PATH`.
  Supply `--wine PATH` to override the normal Wine distribution. Omit
  `--headless` to open a window. `up --seed-data DIR` copies a data root into
  the run. Runner input includes `ctl click X Y`, `ctl key enter` and
  `ctl text TEXT`. Use `wait window TEXT` or `wait hit X Y [TEXT]` for UI state.
- **Android** runs on the device's screen. Start with `doctor android`,
  `devices` and `use android --serial SERIAL --exe PATH`, where PATH is
  absolute on the device and readable by apps, such as a folder pushed to
  `/data/local/tmp`. With one authorized device the serial is optional. Unlock
  the screen. `up` installs the development APK, adds the executable to its
  library and starts it through the launcher, then waits for the debugger. It
  asks that process for a debugger through its private cache using `run-as`,
  and reaches the launcher page through its DevTools socket. `--app` instead
  of `--exe` only opens the launcher: start a game on the phone, then use
  `wait ready`. An installed development APK signed with another key has to be
  uninstalled first, which deletes its library and saves. The phone supports
  one active debugger. `ctl tap X Y`, `ctl swipe X Y X2 Y2`, `ctl keyevent KEY`,
  `ctl text TEXT` and `shot` require the development app in front. `down`
  force-stops that app. Save in the game first. After `down` reports `exited`,
  you can unplug the device. If the connection is already lost, reconnect
  or use `down --forget` to detach locally. This leaves the app running if
  it was still open.
- **Android runner on screen** is `up --runner`, with
  `use android --exe PATH --wine DIR` and paths readable by apps. It runs
  adv-run with sound in the app `org.hitode.runner` without the launcher and shows the
  frame rate, the mean frame time and the 99th percentile of the last second.
  Use it to repeat builds of native code. The small app installs once; each
  `up` copies the new library into it. `--binary` takes `libadv_run_screen.so`.
  Recreating the Activity reattaches the window to the same session. A normal
  exit records the guest exit code for `wait exit` and ends the runner process.
  A forced stop has no guest exit code.
  Touch, `ctl`, `shot` and `down` work as for the launcher. Guest dialogs are
  only logged. Its saves and Wine prefix stay in the app between runs, apart
  from the launcher's. Close a running launcher first.
- **Android headless** needs `up --headless` and `use android --exe PATH --wine DIR`
  with absolute paths already accessible to the device shell. Use it for
  unattended mechanism checks; it draws nothing on the screen. It pushes the arm64 runner
  and uses the same controls as on Mac. The broker accepts commands over a
  Windows named pipe or a Unix socket. Keep the same temporary directory
  across invocations. The Android runner's temporary prefix and data are
  removed at exit.
- **Build and observe** with `up` or skip the build with `up --binary PATH`
  pointing to a matching local runner or APK. Runner `up` and `wait ready`
  wait for the debugger. For visible progress use `wait frames N` (additional
  frames). `wait exit` includes the runner exit code. `status` and `live`
  report lifecycle flags and ages of the last frame and execution step.
  A still screen can be normal. Ctrl+C ends monitoring. Use `logs` for stderr
  or APK logcat and `logs build` for the latest build.
- **Measure** with `rec` and `stop` during one game. Stop leaves it running.
  The interval folder holds both counter snapshots, deltas, timeline and
  samples between the two target timestamps. Histories are bounded.
  `sample_coverage` is `start_retained` when a preceding sample is present,
  `unknown_start` otherwise, or `none` without samples. Check first and last
  sample times. Counter deltas are independent of sample retention.
- **Diagnose** with `triage stall` (threads and API gaps), `slow` (retirement,
  modules and slow paths), `graphics` (D3D9, API gaps and screenshot) or
  `audio` (device and PCM counters). `--seconds` scopes histories. Reports
  show current session totals. If the guest cannot answer, inspect
  `partial` and `errors` in `summary.json` alongside the immediate evidence.

Add `--json` for UTF-8 stdout with `command` and `ok` on each result.
`live` emits one object per line. Other commands emit one object on completion.
Exit codes are 0 for success, 1 for operational errors and 2 for usage errors.
Failures include `error.code`, `error.message` and, when available, a suggested
`action`, `log` or `run`. Use bounded waits and `live --count N` in automation.
`wait --timeout` gives device checks and debugger polling one shared deadline.
A reply arriving after that deadline is a timeout.
A successful wait for exit means the process ended. Inspect `exit_code`
for its outcome.

## Live sessions: the debugger

For a stall, freeze or stutter the user sees, attach to the session they are playing instead of replaying it. Start `adv-run --debug`, or the launcher or `adv-run` with `ADV_DEBUG=1`. The session serves a socket under the temp folder's `hitode-debug/` and prints its path. Serving changes nothing in execution, so samples and timelines show the game as played. `observe on` records every host call, for `calls` and `boundary`, at the cost of direct bodies and computation (EXEC-CALL-1); `observe off` restores them.

```
python3 tools/debug/hitode_debug.py list               # sessions, newest first
python3 tools/debug/hitode_debug.py [--pid PID]        # prompt; or append one command
```

For Android sessions started outside the development CLI, run `adb shell setprop debug.hitode.debug 1` before starting the game; the session then serves the abstract socket `hitode-debug`, and `hitode_debug.py --adb` forwards to it. Host functions are named from the unstripped `target/aarch64-linux-android/release/` library of the same build (or `HITODE_ANDROID_LIB`) through the NDK's `llvm-symbolizer` (`llvm-symbolizer.exe` on Windows, under `NDK_HOME` or `ANDROID_NDK_HOME`). The debugger honors `CARGO_TARGET_DIR`. For `tools/dev.py build android` set `HITODE_ANDROID_LIB` to that build's `aarch64-linux-android/debug/libadv_launcher.so`.

- **At once, even while the guest is wedged:** `info` (build, platform, media and GPU features), `timeline` (one row per presented frame with execution-thread busy time, stamped when its execution slice of up to 20 ms ends; on Android, `dumpsys SurfaceFlinger --timestats` gives the intervals on the display), `samples` (the in-process sampler, 500 Hz by default, one minute kept; arm64 hosts. Linux and Android interrupt the running thread with SIGPROF and count a sleeping one as waiting), `profile off|HZ`, `mark`, `marks`, `snaps` and `pull`.
- **At the next guest boundary, or a timeout that says the execution thread is stuck:** `observe on|off`, `threads` (state, waits, wait objects, parked API, caller and scanned return addresses), `stack`, `calls` (the last 256 host calls, while observing), `gaps` (unavailable and missing APIs, stubs, message boxes, failed lookups), `modules`, `mem`, `dis`, `slow [reset]` (helper and interpreter runs by EIP) and `report`.
- **Shaped by the client:** `tl` lists frame gaps and whether the thread was busy or waiting; `prof` splits samples into slices (`--range A:B` narrows to one stall) and names the hottest guest units (module+offset), guest instructions with the part of their code (body, cold, x87-entry, x87-publish, x87-wide for integer x87 arithmetic, fp-status for the SSE slow path through FPSR, host below them, or a shared stub such as `stub:lookup`) and host functions. A snapshot also lists its hottest instructions with their form and host code size by part, and `prof` and `analyze` group samples by instruction family, so scattered hot instructions add up by mechanism.
- **Effective speed:** `speed [SECONDS]` joins execution-thread sample shares with cumulative retired counts by execution form. `--range A:B` selects seconds from the first counter checkpoint, `--marks A:B` selects two mark indices, and `--frame N` selects the gap ending at frame N. Snapshots support the same command. The table gives samples, shares, retired instructions, estimated ns/instruction and effective MIPS, followed by the hottest guest units for each form and host calls by function. Translated code, operation helpers, interpret calls and interpreter execution have instruction denominators; Interpreted REP elements have their own work denominator and do not enter the instruction total twice; native REP elements count as translated work, since telling them apart would cost emitted code. Access, host calls, memory, waiting and other host work have time but no instruction denominator. Windows trim inward to recorded execution boundaries; the printed checkpoints define the measured interval. Missing samples or zero denominators produce `n/a`. Sampling estimates wall time on the execution thread, including scheduling effects; total active time excludes sampled waits. Engine and frame reports store `retired_forms` in the order translated, apply, interpret, interpreter, REP elements. Wine units retain raw guest addresses because samples lack process identity. Samples without a recoverable unit are listed as unattributed.
- **Analysis:** `analyze` snapshots now and, for each frame gap, gives its sample shares, a speed table for each busy gap, the hottest guest regions (nearby units of one module merged), host functions called from them, slow paths near them and a one-line verdict: waiting, generated code, overhead parts of generated code (stubs, x87 entry or publication), host calls from guest code, or translation. `watch` pulls and analyzes every new snapshot until the session ends and appends the reports to `target/investigations/debug/<pid>-analysis.txt`. Run it in the background while the user plays.
- **Snapshots:** **Alt+Shift+F12 (Option+Shift+F12 on a Mac)** in the game window marks the moment and keeps a snapshot of the last 30 seconds in `<data-dir>/debug/`; `snap` takes one on request. A frame gap of 250 ms or more that the execution thread spent mostly in guest steps takes one by itself 2 s later (up to 32 per session); waiting gaps do not, since engines that present only on change leave them on every still screen. A snapshot holds the raw samples, slow paths since the previous snapshot and the runner's image and base, so `--snapshot FILE tl|prof|analyze` works after the session has ended. The client saves snapshots under `target/investigations/debug/`; they hold game text and stay local.

Wine sessions use the same debugger in headless and windowed runs. `info` names
which stack is running. `modules` and `threads` list the session's processes;
`mem`, `dis`, `stack`, `calls` and `slow` inspect the presented process. `calls`
records NT/Unix and host-module boundaries, not calls between Wine PE modules.
`gaps` reports Wine stub raises, host syscall stubs, and host-module capability gaps recorded across the session's processes.
Addresses in the distribution's modules are named `module!function+offset`
from the code identity tables when the mapped image's headers match them.
Timeline execution counters cover the process family, including exited children.
The report's `wine_boundaries` counts the family's system calls (NT and win32k
tables), Unix calls by library and code, and server requests by name, each with
the host time of its synchronous part; a system call's time includes the
requests it sends, and guest continuations and waits are not counted.
Samples lack guest process identity, so Wine profile summaries keep raw guest
addresses and omit process-specific instruction forms and code sizes.

## Reproducing and driving

**Control commands.** `--control-stdin` takes one command per line:

- Input: `input MESSAGE WPARAM LPARAM` and `window-input WINDOW MESSAGE WPARAM LPARAM` (raw window messages, as recordings carry them), `click X Y`, `move X Y`, `mouse-down X Y`, `mouse-up X Y`, `right-mouse-down X Y`, `right-mouse-up X Y`, `key VK`, `key-down VK`, `key-up VK` and `text STRING`.
- Menus and dialogs: `menus`, `menu ID`, `dialogs`, `dialog ID`, `dialog-track ID VALUE` and `dialog-close`.
- App activation: `activate 0` and `activate 1`, as a frontend reports switching away and back.
- State: `windows` (presented frames, the displayed top-level window, focus, active and capture windows, and each top-level window's class and text) and `hit X Y` (the window a click there reaches, or `null`). Poll them to wait for a screen instead of sleeping a fixed time; `play_session.py` steps do this with `wait`.
- Records: `capture PATH`, `report PATH` and `memory ADDR LEN`.
- Measurement and flow: `reset-metrics`, `await-frame HASH TIMEOUT_MS ...`, `resume` and `close`.

**Interactive sessions.** `tools/debug/hitode_control.py start` takes the launch options of `play_session.py` (`--binary`, `--exe`, `--wine`, `--output`, `--mode`, `--headless-gpu`, `--audio`, `--seed-data`, `--pin-runner` and the rest), prepares the run folder the same way and starts the runner under a background broker that holds its `--control-stdin`. The call returns once the session serves; the game then keeps running between commands, and each command is one shell call from any terminal or agent:

```
python3 tools/debug/hitode_control.py start --binary <bin>/adv-run --exe "$ADV_SAMPLES/<game>/<exe>" \
    --wine <dist> --output target/investigations/<topic>/<run> --headless-gpu [--debug]
python3 tools/debug/hitode_control.py status                   # frames, focus, visible windows
python3 tools/debug/hitode_control.py shot title                # prints the PNG's path
python3 tools/debug/hitode_control.py click 400 300
python3 tools/debug/hitode_control.py key enter                 # names or virtual key numbers
python3 tools/debug/hitode_control.py wait --timeout 60 frames 30
python3 tools/debug/hitode_control.py checkpoint menu reset     # NAME.json, NAME.png, reset-metrics
python3 tools/debug/hitode_control.py                           # prompt
python3 tools/debug/hitode_control.py close
```

- Any control command above passes through and prints its acknowledgement; a failed one exits with status 1. `--pid` picks a session when several run, and `list` shows them.
- Without `--seconds` the runner has no wall-clock limit, so end each session with `close`. `--debug` also serves the debugger, whose socket `status` names, so `hitode_debug.py` reads the same session.
- Acknowledged input, waits, checkpoints and `close` are appended to `<run>/schedule.jsonl` with their times since launch; queries are left out. `play_session.py --schedule <run>/schedule.jsonl` replays the explored session into a new run folder.

**Recording play.** `--record-input PATH`, or `ADV_RECORD_INPUT=PATH` for the launcher, writes the player's window input as a `.jsonl` schedule, one `{"at", "command"}` step per line, timed from process start. `play_session.py --schedule PATH.jsonl` replays it headless; add `checkpoint` steps by hand where captures are wanted. Steps run at their recorded time, so a build that runs slower may reach a screen later than the recorded click.

Coordinates are guest canvas coordinates, so they change with the guest resolution and the game's window or full screen setting.

**Replay with `play_session.py` and a JSON schedule.**

- `at` is seconds since process start. `checkpoint` saves the picture and report, and `reset_metrics` starts a new measurement window.
- Reusable scenarios without paths go into `tools/performance/scenarios/`. Do not write a private driver script.
- To reproduce headed conditions without a window, use `play_session.py --mode hidden --audio --mute-audio` without capture or trace. This keeps the interactive compile budget and the real audio device path. Headless runs have a different background compile budget.
- To sample at the same time, wait until the schedule passes `reset-metrics`, then start a sampler on the same PID.

Headless runs check mechanisms. Judge a change by what its code path does and by counts that do not depend on machine load, not by timing two builds against each other. A headless result states its conditions and does not stand for headed frame rate, input latency or power use; the user judges those on the target platform.

## Performance work

- **Targets.** ARM macOS, iOS and modern Android share the a64 engine and get the same optimizations. Do not change the a64 contract in [docs/spec/a64.md](spec/a64.md) without a maintainer.
- **Priorities.** First, transitions and animations run at the game's own pace without stutter or runs of dropped frames. Second, Ctrl skipping advances the story fast; dropped frames there do not matter. Third, the first start may be slower, but not much.
- **Baselines.** Normal play has no audio dropouts, a click shows on screen within 100 ms at p95, and waiting for input costs almost no CPU. Frames that are slow natively do not count, load pauses are judged on their own, and steady state comes before one-time costs.
- **Spend where it shows.** Never trade away what a player perceives: stutter, dropped frames, slow loads, audio glitches. Shrink what a player cannot see, such as hashing, copies, host calls, wakeups, memory bandwidth and diagnostics, and move what must stay to moments nobody notices. When unsure, keep the experience and prove the saving with counts.
- **Mechanism first.** Read the code path that costs, then run one measurement that tells hypotheses apart; prefer shared fixes over patching functions one by one. CPU translation, memory, scheduling, codecs and presentation can change together, so current boundaries are not limits.
- **Correctness first.** A missing or wrong implementation is never explained away as slowness. A game limited only by emulation speed may ship with that boundary recorded.

## Performance attribution

1. **Start from a native baseline.** Use the same EXE, the same configuration and the same point in the game. Compare how long it takes to reach a point or how much the story advances per unit of time, not only frame counts.
2. **Compare function shares with native.** A function near zero natively but high under Hitode usually means the guest took another path, such as a different device capability. Shares close to native but a much slower whole means a general cost in generated code.
3. **For scattered hot spots, look for shared costs** such as memory checks, register spills, region entry and exit, REP and helper round trips. Do not patch functions one by one.
4. **`--profile` disables region linking** and creates entries that normally do not exist. Use it only to count entries.
5. **A single-thread sample covers only that thread.** Admitted computations also run on workers; include their samples and whole-process CPU when comparing parallel execution. Sampling suspends threads, so read results as shares.

```
# native baseline: CPU per thread, EIP of the busiest thread by module and function
python tools/performance/native_sample.py sample <run> --name <game.exe> --seconds 20 [--threads 2] [--while-key ctrl]
python tools/performance/native_sample.py report <run>
# runner: region table jit-<pid>.tsv and instruction table insn-<pid>.tsv
ADV_JIT_MAP_DIR=<run> <bin>/adv-run <exe> ... --report <run>/report.json
# sampling: pc-samples.tsv, sample-modules.json, optional region code and host stacks
python tools/performance/pc_sample.py <run> --pid <pid> --seconds 20 [--dump-regions <hex,...>] [--stack]
python tools/performance/attribute_pc.py <run>
python tools/performance/native_hotspots.py <run> <guest_start>   # machine code and samples of a hot region
python tools/performance/native_hotspots.py <run> --summary       # generated code cost by part and category
python tools/performance/stack_report.py <run> [--focus <name>]   # host call stacks
# macOS, also the launcher: one-second slices with guest regions and, with --instructions, guest instructions
ADV_JIT_MAP_DIR=<run> <launcher or adv-run> ...
python3 tools/performance/macos_sample.py record <run> --pid <pid> --seconds 30
python3 tools/performance/macos_sample.py report <run> [--thread <name>] [--from <ms> --to <ms>] [--instructions]
python3 tools/performance/macos_sample.py code <run> [--thread <name>] [--region <hex>] [--listing <n>]   # generated code by host-instruction role
python3 tools/performance/macos_sample.py loops <run> --region <hex>   # loops of each generated form of a guest region
python3 tools/performance/macos_sample.py coverage <run>... [--thread <name>] [--top <n>]   # how far each hot region got toward the optimized form
python tools/performance/compare_loop_profiles.py <base> <cand>
# before running: what a module will ask of the CPU
python tools/survey/module_profile.py <module> [--json <out>]
```

- `native_sample.py --while-key ctrl` samples only while the key is held, to measure skipping. Count work that a native game spreads over threads against the single Hitode thread.
- `macos_sample.py code` disassembles the sampled region from `code-<pid>.bin` (needs `capstone`) and splits its host instructions by register role (A64-REG-1): guest memory, `CpuState` and `Runtime` accesses, branches, flags, countdown, x87 state words, floating-point arithmetic and moves. Static counts cover the inline path; samples on the consumer of a load usually wait for the load.
- `ADV_JIT_MAP_DIR` buffers its rows and flushes them whenever a run report is written and when the process exits, so read the files after either. It marks each region row with its form, `a64` or the optimized `a64-opt`, and writes `opt-<pid>.tsv`, which follows each hot loop from its promotion and extent to the first refusal: an excluded instruction, the proof stage that stopped and the instruction it stopped at, or the optimized form's reject. A loop that passes is requested, built and installed. A worker computation proof logs `computation refused` with its stage and the instruction it stopped at, or `computation proved` and whether iterations split. `macos_sample.py loops` lists every form of a guest region by backward branch, innermost first, with host instruction, stack, memory and branch counts, so the optimized and ordinary forms of a unit compare without timing.
- The opt log adds `resident` rows with `cold`, the guest site EIP, the reason and the cumulative count at powers of two for each head, site and reason. The `checked`, `cut` and `refused` rows give the site and reason for a rebuild. A `declined` row gives the head and the cold reason when a cut would remove every path to a latch. A `demoted` row gives the head, zero-based version index, entry count and estimated iterations at the probation decision. Report diagnostics count resident cold exits and their resulting cuts, refusals and demotions by reason, along with page crossings completed in the form. With the map enabled, `resident_entries` counts entries that passed the resident guards.
- A `vectorized` row gives the loop head, kernel, batch lane count and affine stream count. A `loopreject` row gives the head and the reason the loop stage left it scalar.
- `macos_sample.py coverage` joins the samples with `opt-<pid>.tsv`: each hot region with its share, the part spent in the optimized form, its enclosing loop and the furthest step that loop reached, then a summary by step over all runs, each run weighted equally. `unlooped` marks a sampled EIP that no nearby trace loops around. It reads `<run>/samples.tsv` when present: the debugger's `samples` output (`ADV_DEBUG=1`), whose guest rows carry the generated-code PC. It is in process and keeps sampling under load, where `record` can come back empty.
- `native_hotspots.py --summary` gives host instructions per guest instruction, split by check, body, pure and slow, and the share of stack accesses. Untagged code counts toward the next tag, so the check share is a lower bound.
- JIT code has no unwind information, so host stacks stop at native regions. They answer who calls a host function, not which guest code ran.
- `--schedule-profile <run>/schedule.tsv` with `analyze_schedule.py` covers scheduling, locks and long frames; `play_session.py --schedule-profile` writes it into the run. Its `compute_done` rows give each computation job's retired instructions, and `compute_opt` rows the part an optimized form retired. Its `owner_frame` splits the execution thread's wall per guest frame into guest code, inline host services, host waits, computation rounds and the rest, beside the owner work the frame load measured. `computation` gives the optimized share by entry. `--window-s` keeps the last seconds of a scripted run, past its startup. Its checkpoint reports include bounded wait-source, wake lateness and ready-to-dispatch distributions, also in windowed runs. Its `input_responses` follow each click, key or wheel press to the frames after it and split the execution thread into guest runs, polling-round waits and all-blocked waits, so a felt stall in a windowed run gets its cause. `--host-profile <csv>` gives API service time.
- `ADV_LOOP_COVERAGE=1` with `--report` writes `*.loops.tsv` for `loop_coverage.py`. It ranks by instruction weight, not time.
- `ADV_INTERP_PROFILE=<file>` profiles the interpreter.
- On macOS, `play_session.py` writes cumulative process CPU time and memory to each checkpoint's `*.process.json`. Subtract CPU time and `wall_seconds` between checkpoints for whole-process core usage; 1.0 means one fully occupied core.
- Checkpoint reports of `--frame-budget` and `--host-profile` carry cumulative `host_services_csv`. Subtract two checkpoints for the service time and count of a fixed segment; it includes handlers and continuations and excludes guest callbacks and waits.

A finding goes into the commit or pull request that acts on it, with the baseline configuration, the sample count and window, and the hypotheses ruled out.
