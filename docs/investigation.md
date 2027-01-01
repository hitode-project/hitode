# Investigation

Use [development sessions](#development-sessions) to run a game, the
[live debugger](#live-debugger) to inspect a running game, or
[record and replay](#record-and-replay) to reproduce an interaction.
See [building](building.md) for prerequisites and
[configuration](configuration.md) for switch defaults.

## Local output

Keep runs under `target/investigations/<topic>/<run>/` and temporary scripts
under `target/scratch/<agent>/`. Refer to games through `$ADV_SAMPLES`.
Only share statistics and conclusions within the
[content boundaries](../CONTRIBUTING.md#content-boundaries).

- Record the command, environment, runner and EXE SHA-256 hashes, OS, page
  size, engine and build. `play_session.py` writes `session.json`. Otherwise
  keep `cmd.txt`. Identify hardware, QEMU, cross builds and fixtures separately.
- Pin the runner and any dynamic FFmpeg libraries in the topic or run's `bin/`.
  Give each run its own `--data-dir`. Seed it with `--seed-data DIR` if needed.
  **Wine can write to the original game folder even with a separate prefix.**
- Put reusable analysis in `tools/` with input and output documentation and a test.

## Tools by symptom

Unless a path is given, scripts in this table live in `tools/performance/`.

| Symptom | Start here | Follow up |
|---|---|---|
| Startup hangs, error box, early exit | `sample_matrix.py --wine <dist> --only <id> --trace`, then the first failure in the report | `trace_hresult.py` summarizes failed HRESULTs. |
| Smoke test after a personality change | `sample_matrix.py --wine <dist> --quick` over `tools/performance/startup-smoke.json`, then `matrix_gate.py --require-frames --frame-tolerance 1` | One game per engine for 10 seconds. A run with zero frames or a new structural warning is a regression. |
| Failure after input | [Record and replay](#record-and-replay) | Add a checkpoint before the failure. |
| Wrong picture | `capture` or `checkpoint` | Compare `--gpu-software` and inspect `d3d9 frame` for damage propagation. |
| Black video | `--report` → `native_media` | Compare sample requests, `reader_events` and stream reads. |
| Slow start, stutter or slow Ctrl skip | `triage slow` | [Performance attribution](#performance-attribution) |
| Sound | `triage audio` and `--report` → `pcm` | `ADV_AUDIO_TRACE` with `ADV_AUDIO_DUMP_DIR`, or `play_session.py --capture-audio` and `analyze_audio_capture.py` |
| Text and fonts | `ADV_TEXT_DIAGNOSTICS=1` | `ADV_FONT_PROFILE` |
| mmio and RIFF | `ADV_MMIO_TRACE=<file>` | Inspect the read sequence. |
| Export or ordinal mismatch | `tools/abi/system_exports.py` | `tools/abi/import_ordinals.py --check` |
| Android 16 KiB page compatibility | `tools/android/check-apk.py <apk>` | Check ELF and ZIP alignment. |
| Upscaling shader changes | `tools/upscaling/generate.py <slangc>` | Check regenerated WGSL. |

### CPU and JIT

| Symptom | First | Then |
|---|---|---|
| Suspected CPU semantics | Replay with `--backend interpreter`. If too slow, use `ADV_JIT_VERIFY=1` or `strict` with the JIT. | Bisect with `--no-region-linking`, `--sync-compilation`, `--no-tiering` and `--compile speed`, then write a Unicorn differential test. |
| Interpreter state | [Bounded traces](#traces) | Check stack and operand values. |
| Tier 0 throughput | `cargo run -p adv-cpu-core --release --example tier0_baseline -- --seconds 2` | `--seconds` sets duration per case and `--iterations` sets loop work per run. |
| CPU suite results | `tools/cpu/acceptance.py [--strict] <logs>` | On AArch64, `tools/cpu/arm64-check.sh <ref>` runs the suite once and judges it both ways. |
| Execution cliffs and tier verification counts | `tools/survey/cliffs.py <report.json> ...` | Groups plain and verify runs and uses only each run's final report. |
| AArch64 execution cost | `engine_bench` example in `adv-cpu` | Compares the interpreter and the platform engine through `Backend` only, in ns per guest instruction. |
| Static discovery coverage | `tools/performance/static_coverage.py` | Estimates coverage from wall-clock samples. |

### Traces

`--trace` logs calls and changes timing. `# terminal` marks a non-returning
exit. `# cpu_fault` precedes exception handling, so the fault may be handled.
Interrupts use `# raw_interrupt`.

For `--backend interpreter` set `ADV_INTERP_TRACE_DIR` to an existing local
output directory and `ADV_INTERP_TRACE_RANGES` to comma-separated
`<start>..<end>` half-open PC ranges. Inspect `interpreter-*.jsonl`.
[Trace settings](configuration.md#environment-variables) bound the output,
delay the start or add operands. A DWORD watch identifies a writing block
at dispatch boundaries. `ADV_JIT_VERIFY=strict` stops at the first mismatch.
All addresses and traces stay local.

## Development sessions

Run `tools/dev.py` from the checkout (`python` on Windows). Each worktree
keeps one active session under `target/dev/`. `use` selects the next launch.
Run output goes to `target/investigations/dev/`.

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

| Target | Selection and launch |
|---|---|
| Mac | Use a smoke configuration name or `use mac --exe PATH`. Override Wine with `--wine PATH`. Omit `--headless` for a window. |
| Android launcher | Run `doctor android` and `devices`. Select `use android --serial SERIAL --exe PATH` with an app-readable device path. Unlock the device and run `up`. With `--app` in place of `--exe`, start the game manually and `wait ready`. |
| Android runner | Close the launcher. Select `use android --exe PATH --wine DIR` with app-readable paths, then `up --runner`. The runner keeps separate saves and prefix. Guest dialogs appear as Android dialogs with text and buttons; text fields and lists need the launcher. |
| Android headless | Use the same selection with absolute shell-readable paths and `up --headless`. Keep the same temporary directory across commands. Temporary prefix and data are removed on exit. |

`up --binary PATH` reuses a matching runner or APK. On Android, uninstalling
an APK signed with another key deletes its library and saves. Keep the app in
front for `ctl tap X Y` and `shot`. Save before `down` force-stops it.
`down --forget` detaches locally if the device disconnects.

- **Progress.** `status`, `live`, `logs` and `logs build` show lifecycle and
  build state. `wait frames N` counts additional frames. Check `exit_code`
  after `wait exit`. In automation use `--json`, bounded waits and `live --count N`.
- **Measure.** `rec` and `stop` save counter deltas, timeline and samples
  while leaving the game running. Check `sample_coverage` and sample times.
  Counter deltas remain usable if the sample history rolled over.
- **Diagnose.** Use `triage stall`, `triage slow`, `triage graphics` or
  `triage audio`. `--seconds` limits history. Reports show session totals.
  If the guest stops responding, check `partial` and `errors` in `summary.json`.

## Live debugger

For an Android release, extract the matching `*-android-arm64-symbols.zip`
and point `HITODE_ANDROID_LIB` at its `libadv_launcher.so`. The archive records
the SHA-256 of the packaged library and retains line tables for `llvm-symbolizer`.
On Apple platforms use `atos` with `adv-launcher` from `*-macos-arm64-symbols.zip`
or `Hitode` or `HitodeJIT` from `*-ios-symbols.zip`. Match the UUID to the crash
report with `xcrun dwarfdump --uuid`. Apple archives retain function names.
Source lines require a build with debug line tables.

Packaged Wine keeps Hitode's full code identity tables. Guest `dbghelp` falls
back to exports in the absence of other debug data. To inspect private COFF
names in the guest, set `ADV_WINE_DIST` to the original pinned distribution
before building.

Start `adv-run --debug` or set `ADV_DEBUG=1` for the launcher or runner.
Attach to the session where the problem occurred.

```
python3 tools/debug/hitode_debug.py list               # sessions, newest first
python3 tools/debug/hitode_debug.py [--pid PID]        # prompt; or append one command
```

On Android outside `tools/dev.py`, run `adb shell setprop debug.hitode.debug 1`
before launch and use `hitode_debug.py --adb`. For symbols point
`HITODE_ANDROID_LIB` at the same build's unstripped library and set
`NDK_HOME` or `ANDROID_NDK_HOME`.

| Question | Commands |
|---|---|
| Is the execution thread stuck? | `info`, `timeline` and `samples` respond immediately. `threads`, `stack`, `gaps` and `report` need a guest boundary. |
| Which calls ran? | `observe on`, `calls`, `boundary`, then `observe off`. Observation disables direct bodies and computation, changing cost. |
| Where did the frame time go? | `tl` for gaps, `prof` for sample shares, `speed` for retirement rates, `analyze` for a combined snapshot. |

Press **Alt+Shift+F12** (Option+Shift+F12 on Mac) or use `snap` to keep the
last 30 seconds. Inspect later with `hitode_debug.py --snapshot FILE analyze`.
Snapshots can contain game text. Wine execution counters include exited
children. Samples lack guest process identity.

## Record and replay

For direct control of a runner, use [hitode_control.py](../tools/debug/hitode_control.py).
Add `--pid PID` to select among sessions. Always end with `close`.

```
python3 tools/debug/hitode_control.py start --binary <bin>/adv-run --exe "$ADV_SAMPLES/<game>/<exe>" \
    --wine <dist> --output target/investigations/<topic>/<run> --headless-gpu [--debug]
python3 tools/debug/hitode_control.py click 400 300
python3 tools/debug/hitode_control.py key enter                 # names or virtual key numbers
python3 tools/debug/hitode_control.py wait --timeout 60 frames 30
python3 tools/debug/hitode_control.py checkpoint menu reset     # NAME.json, NAME.png, reset-metrics
python3 tools/debug/hitode_control.py close
```

The controller records acknowledged input, waits, checkpoints and close in
`<run>/schedule.jsonl`. For manual play, use `--record-input PATH` or
`ADV_RECORD_INPUT=PATH` in the launcher. Raw `--control-stdin` accepts
one command per line, including `windows`, `click X Y`, `capture PATH`,
`report PATH`, `reset-metrics` and `close`.

```sh
python3 tools/performance/play_session.py --wine <dist> --binary <runner> --exe <exe> --schedule <run>/schedule.jsonl --output <replay>
```

- `at` is seconds since launch. Coordinates refer to the guest canvas.
  Keep resolution and window mode fixed. A slower build may miss timed input.
- For Ctrl skipping, measure time between the same two story events. Pick
  distinct, repeatable pictures and take each `frame_fnv1a64` from a
  headless `report`. On either guest width, `await-frame START 30000`
  freezes at the start. Then `await-frame END 30000 hold 17` resumes
  with Ctrl down and releases it at the end. Use the second receipt's
  `elapsed_us` for wall time. Verify both frozen pictures, discard misses
  and compare the same route. Frame counts do not measure story progress.
  Report the receipt's `check_us` alongside elapsed time. It measures
  readback and matching during this interval. Use `probes` to avoid a
  full hash on obvious mismatches. The report's `scene_gate` gives
  cumulative costs. Send
  `resume` to continue or `close` to finish.
- Add `checkpoint` to save the picture and report, and `reset_metrics` to
  start a measurement interval. Keep path-free scenarios in `tools/performance/scenarios/`.
- Use `--mode hidden --audio --mute-audio` without capture or trace for the
  interactive compile budget and real audio path. Headless uses a different budget.

## Performance work

- Keep macOS, iOS and Android optimizations shared. Changes to the
  [a64 contract](spec/a64.md) require a maintainer.
- Prioritize smooth transitions and animation at native pace, then fast Ctrl
  skipping, then startup. Frame drops during skipping are acceptable.
- In normal play aim for uninterrupted audio, visible click response within
  100 ms at p95 and almost no idle CPU. Separate native stalls, loads and
  steady state. Resolve missing or incorrect behavior before judging speed.
- Inspect the costly path and measure what distinguishes competing explanations.
  Support [speed claims](../CONTRIBUTING.md#evidence) with work counts.
  Record the baseline, sample count, window and hypotheses ruled out in the PR or commit.

## Performance attribution

Match the native EXE, settings and scene. Compare story progress and function
shares. A newly hot function can indicate a different guest path. Similar
shares with higher total cost suggest shared overhead. Include workers and
whole-process CPU. Sampling suspends threads, so interpret samples as shares.

| Question | Tools in `tools/performance/` unless noted |
|---|---|
| Native Windows baseline | `native_sample.py sample <run> --name <game.exe> --seconds 20`, then `native_sample.py report <run>`. Add `--while-key ctrl` for skipping. |
| Generated code | Set `ADV_JIT_MAP_DIR=<run>`. Run `pc_sample.py <run> --pid <pid> --seconds 20` and `attribute_pc.py <run>`. Maps flush at report or exit. Use `native_hotspots.py --summary` and `stack_report.py` for host costs. |
| macOS | With the same map setting, run `macos_sample.py record <run> --pid <pid> --seconds 30`, then `report`, `code`, `loops` or `coverage`. Compare with `compare_loop_profiles.py <base> <cand>`. |
| Android | `ADV_PERF_MAP_DIR=<run>` with simpleperf and `arm64_hotspots.py`. See `tools/android/run-cpu-tests.ps1` and `tools/android/summarize-baseline.py`. |
| Pacing and locks | `--schedule-profile` with `analyze_schedule.py`. On macOS use `frame_host.py <schedule> --from-s A --to-s B --one-period`. |
| Frame costs | `play_session.py --frame-budget` adds clock reads. Leave it off for startup timing. Subtract checkpoint totals for the interval. |
| Static cost and entry counts | `tools/survey/module_profile.py <module>`. Use `--profile` only for entry counts because it disables linking. |
| Isolated costs | `adv-os` example `heap_service` or `adv-sync` example `wait_precision` |
