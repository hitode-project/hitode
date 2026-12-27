# Building

This page lists how to build, test and package each front end. Games are never part of a build: point `ADV_SAMPLES` at your own game folder when a command needs one.

To build installable apps on an Apple silicon Mac, run `python3 tools/macos/package_launcher.py mac`, `ios`, `android`, or `all`. Before compiling, it lists every missing tool with the command that installs it. See [Launcher](#launcher).

## Requirements

- Rust stable with rustfmt, and Python 3. For automatic Wine downloads use
  Python 3.12+ or an earlier build with `tarfile` extraction filters. With
  older system Python, set `ADV_WINE_DIST` to an unpacked distribution.
- CMake, for the test-only Unicorn reference in `adv-unicorn`.
- For video: FFmpeg 8 headers and libraries, and libclang for bindgen. Set `FFMPEG_DIR` to the FFmpeg root with `include` and `lib`, and `LIBCLANG_PATH` to the folder holding libclang. The libraries must match the target architecture.
  - Development on a Mac may use Homebrew: `brew install ffmpeg@8`, then `export FFMPEG_DIR=$(brew --prefix ffmpeg@8) LIBCLANG_PATH=$(dirname "$(dirname "$(xcrun --find clang)")")/lib`. `tools/check.py` fills in these two values by itself when they are unset, as do `tools/env.py`, `tools/lint.py` and `tools/smoke.py`, which share that discovery with the iOS and Android toolchains.
  - Release packages never use Homebrew: they link the pinned static FFmpeg that `tools/macos/build.py` builds (below). On macOS, `media` also links the system VideoToolbox and CoreMedia frameworks required by that build.
  - Without FFmpeg, everything except `media` builds and tests: leave out `adv-shell/media` and test single crates with `-p`, since the workspace suites (`cargo test --workspace`, `cargo test-full`) build the launcher.
- For the launcher: Node.js and pnpm.

After cloning, install the pre-commit hook:

```sh
python3 tools/check.py --install-hook
```

The hook runs `tools/check.py` on what is staged: formatting, whitespace, privacy, layering, the TLS roots of HTTP clients on Android, specs, the document list and, when the launcher changed, its type check, Node tests and build. Run `pnpm --dir apps/adv-launcher install --frozen-lockfile` once before committing launcher changes.

## Command-line runner

`adv-run` runs a game with or without a window. `gpu` adds native Vulkan and Metal rendering and `media` adds video through FFmpeg.

```sh
cargo build --release -p adv-run
FFMPEG_DIR=<ffmpeg> LIBCLANG_PATH=<libclang dir> \
  cargo build --release -p adv-run --features adv-shell/gpu,adv-shell/media
```

A dynamic media build needs the FFmpeg libraries next to the runner or on the library search path. Without `media`, video sources fail with `VFW_E_UNSUPPORTED_STREAM` and the report records the gap. `adv-run --help` lists the options.

For an Android arm64 CLI build, run `python tools/dev.py build runner` with
cargo-ndk, the `aarch64-linux-android` Rust target and `ANDROID_NDK_HOME`.
The executable is `target/aarch64-linux-android/debug/adv-run` by default.
This build skips the APK and launcher assets. Set `FFMPEG_DIR` to an Android
FFmpeg prefix, as for the [Android launcher](#android-launcher), to play movies. In an adb shell use
`--headless` with device paths for `--wine`, the executable and a writable
per-run `--data-dir`.

`python tools/dev.py build screen` builds the same runner as a library, with
the small APK that gives it a window and a frame rate display. It also needs
the Android SDK and JDK 21. It skips Tauri, the frontend and Gradle, and
includes FFmpeg under the same condition.
The build creates an Android debug signing key if one is missing. Run it
with `up --runner`, described in
[Development sessions](investigation.md#development-sessions).

## Wine media distribution

Wine 11.0 builds with the patches in `tools/wine/patches`; each one's header
states the Windows behavior it restores. The Windows media modules run
in the guest, including the patched `msadp32.acm` driver and Wine Media reader
stream-name queries. The XAudio2 modules link FAudio with exact buffer
completion and refill scheduling for streaming voices. The host implements the Unix interfaces of winegstreamer
and winedmo through FFmpeg. GStreamer and Wine's
FFmpeg Unix modules are not needed. Build the host runner with `gpu,media`.

On an i386-capable Linux builder with MinGW and i386 FreeType development files,
run `tools/wine/build-media.sh SOURCE BUILD DIST STRIPPED_DIST`. It records the
scalar SSE flags, disabled configure dependencies, the PE-only media target,
patching of SOURCE, installation, debug stripping and the code identity tables
(`tools/wine/identity.py DIST STRIPPED_DIST`, which also runs alone on an
existing pair). An existing build only installs the modules the script lists;
compare checksums of the other installed binaries before and after. `DIST` holds
`usr/local`; the stripped runtime contains its `lib` and `share` directories.

Append `d3d10` to rebuild just the two patched D3D10 PE modules in a
configured Wine build and an existing pair of dists. This updates their
two identity tables. Use isolated output for verifying the graphics build.

Run `tools/wine/prefix-template.sh DIST/usr/local OUTPUT` on that builder, then
install `OUTPUT` at `share/hitode/prefix` in both distributions. The script runs
Wine's registration entry point for the media COM classes and filter mapper.

The media probes are `crates/adv-runtime/tests/probe/media_*.c`; their headers give
the compiler commands. Set `ADV_WINE_DIST` to the installation root and run
`cargo test --release -p adv-runtime --features gpu,media --test wine_media`.
Synthetic fixtures and their FFmpeg generation script live in
`crates/adv-runtime/tests/fixtures/media`; each committed clip is below 64 KiB.
Apple static FFmpeg builds enable VideoToolbox and its H.264, HEVC, MPEG-2 and
MPEG-4 accelerators. Android uses software decoding.

The MIDI output uses OxiSynth and the bundled MIT-licensed FluidR3Mono 2.312
bank. `vendor/fluidr3mono/FluidR3Mono_GM.sf3` is unchanged from MuseScore's
[v2.3.2 sound resources](https://github.com/musescore/MuseScore/tree/v2.3.2/share/sound),
SHA-256 `cfcd66d89e8386823400eca64934b14fbea7bf48ba1f00d21189af1262794ec2`.
Its notices are in `vendor/fluidr3mono/LICENSE`. The bundled bank needs no
runtime downloads or host MIDI setup. Once a device runs, synthesis runs on
its own thread, which the mixer wakes as its lead falls, and otherwise on the
execution owner; either feeds the shared PCM mixer with 80 ms of lead on device
playback time. Native WinMM
consumes wave headers and sequences MIDI streams independently of guest threads,
and native `dmsynth.dll` serves DirectMusic software synthesis through the same
bank and mixer. The authored `tests/probe/midi.c` and `tests/probe/dmusic.c` in
`adv-runtime` check WinMM, MIDI streams, MCI and DirectMusic. Run
`cargo test --release -p adv-runtime --test wine_midi --test wine_dmusic` with
`ADV_WINE_DIST` set.

## Text reader DLL

The pinned Wine distribution contains the x86 reader, so tests, local builds
and releases use the same file. After changing `tools/text_reader`, build it
again, publish a new distribution in `hitode-wine` with the LunaTranslator
source archive attached, and update `tools/release/wine.json`. Use an x86 MSVC
developer prompt with Ninja and CMake 3.20 or newer.
Set `LUNATRANSLATOR` to a checkout of [LunaTranslator at
`1cafa7beee2548a8ad82ff26151bab092378fc88`](https://github.com/HIllya51/LunaTranslator/tree/1cafa7beee2548a8ad82ff26151bab092378fc88).
Set `ADV_WINE_DIST` to an independent copy of the complete stripped Wine
installation. Run from the Hitode root.

```bat
python tools/fixtures/check_hcode.py "%LUNATRANSLATOR%"
cmake -S tools/text_reader -B target/scratch/text_reader -G Ninja -DCMAKE_BUILD_TYPE=Release "-DLUNAHOOK_ROOT=%LUNATRANSLATOR%/src/NativeImpl/LunaHook"
cmake --build target/scratch/text_reader
cmake --install target/scratch/text_reader --prefix "%ADV_WINE_DIST%"
```

On the test and packaging host, point `ADV_WINE_DIST` at that same installation.
Run `cargo test -p adv-shell --lib subtitles` to check the x86 engine callbacks
and that the installed adapter sources match `tools/text_reader`.
The installation keeps `lib/wine/i386-windows/LunaHook32.dll` together with its
original GPLv3 license, attribution and adapter sources in
`share/hitode/licenses/LunaHook/`. The release license archive copies that
directory, whose notice names the exact LunaTranslator revision.
When updating the checkout, update `upstream_revision` and the modification
notice in `tools/text_reader/CMakeLists.txt` and verify the upstream terms.

The adapter exposes
`HitodeAttach` and `HitodeRead` to the emulator. It compiles the x86 engine
collection against a local observation registry and excludes paths that need
code patches, injected scripts or managed helpers. Bakin requires its CLR
helper. The DLL embeds the upstream PiAS, early Leaf and x86 MAGES character
tables. When updating LunaHook, check the table selection in CMake against
the x86 readers and the upstream resource manifest. Ren'Py uses the Python 2
Unicode path, Light.vn uses its read-only sites, V8 uses string hooks and
PPSSPP uses HLE hooks. The reader binds instructions in mapped x86 images.
It cannot bind anonymous JIT code,
including dynamically compiled Mono methods, or run x64 engines.

## Tests

Run the tests of the crates you changed. CI tests downstream crates and the
workspace on every pull request. The full workspace suite and `--affected` are
for batched changes and baseline updates.

`python3 tools/check.py --affected` compares the working tree with the merge
base of HEAD and `origin/master` (or `--base REF`). It includes untracked files.
Use `--dry-run` to inspect the plan. A source change selects its Cargo package
and downstream packages. A change under `tests/`, `examples/` or `benches/`
selects its own package. Add `-p PACKAGE` for consumers of shared files and
other dependencies outside Cargo's graph. You can repeat this option.

The command runs repository checks, Python tests in changed tool directories
and the launcher frontend checks when the launcher changes. For selected
crates it checks default builds where CI does, runs strict Clippy and executes
unit and integration tests. GPU tests require a backend. On Apple silicon,
Wine suites need `ADV_WINE_DIST` or the pinned installation in `target/wine`.
The command checks the current host. Other platforms and the full workspace
remain covered by CI.

```sh
cargo nextest run -p <crate>
python3 -m unittest discover -s tools/<folder>
```

- Every test run has a timeout, so a hang fails instead of running on. `cargo nextest run` kills a test after 5 minutes (`.config/nextest.toml`); install it with `brew install cargo-nextest` or `cargo install cargo-nextest --locked`. Under plain `cargo test`, on Unix hosts, `tools/test-timeout.sh` fails a whole test binary after 15 minutes (`ADV_TEST_LIMIT` seconds). Doctests run outside both.

- `python3 tools/codec/png_reference.py` downloads checksum-pinned libpng sources
  and compiles unchanged row bodies with x86-32 clang under O1, O2 and Os. On
  AArch64, `cargo test -p adv-drv upstream_png -- --ignored` checks these public
  references through admission, native bridges and the guest interpreter.
- `python3 tools/codec/lz77_reference.py` builds pinned zlib 1.1.4's `zmemcpy`
  and an isolated `inflate_fast` copy loop. On AArch64, run
  `cargo test -p adv-drv upstream_zlib -- --ignored`. This checks forward copies,
  including overlapping matches; it does not establish whole-decoder coverage.
- Tests that need a game read it from `$ADV_SAMPLES`. They are ignored or skip when it is unset, so the default run needs no game files.
- Tests that run Wine read the stripped installation from `ADV_WINE_DIST`. The Wine NT integration suite covers static import retries and other Wine loader behavior. Unset, they print `skipped` and pass, so such a run proves nothing about them: set it whenever a change can reach the Wine stack. Under CI (`CI` set) they fail instead; the merge checks fetch the pinned installation with `tools/release/fetch_wine.py OUT dist`. The DWARF layout tests also read the unstripped build beside it, `wine11-sse-dist`, and skip without it. Set, the installation must be complete, with its identity tables and prefix template, or the tests fail. They build their probes from `crates/*/tests/probe/*.c` with `tools/wine/probes.py`, which needs `i686-w64-mingw32-gcc` on `PATH`: each source names its outputs in `Build:` header lines, and a changed source is always rebuilt. Tests reach both only through `crates/adv-nt/tests/common/wine.rs`; `tools/check.py` rejects any other read.
- On AArch64, `tools/cpu/arm64-check.sh <ref>` runs the CPU suite once and judges it both normally and in strict mode.
- Media tests need the FFmpeg variables above: `cargo test -p adv-device --features media`.
- Direct3D 9 builds only with the `gpu` feature, so `cargo test -p adv-dx` skips it without a word: test it with `cargo test -p adv-dx --features gpu`. Test files pulled in with `include!` are outside `cargo fmt`; format them with `rustfmt --edition 2024 <file>`.
- The workspace suite builds the launcher, so it needs the FFmpeg variables too.
- For a LunaHook update, run `python tools/fixtures/check_hcode.py PATH_TO_LUNATRANSLATOR` from an x86 MSVC developer prompt. This compares the checkout's PC H-Code parser and x86 payload limit with the same synthetic cases that `cargo test --release -p adv-shell --lib subtitles` checks on the host. The upstream checkout and the reference executable stay outside the player.
- The default suite must pass on every supported host, so any failure in it is real. A test that needs particular hardware, a GPU backend or an architecture states it with `required-features`, a `cfg` or `#[ignore = "reason"]`. A test that fails intermittently gets its cause fixed, not a retry.

Every pull request runs the workspace on Apple Silicon (`macos-15`), with
independent formatting and strict Clippy gates. Three parallel test groups cover
core/system crates, graphics/runtime crates, and the launcher/JIT helper/storage
plugin. New workspace members join the core/system group unless assigned to
another group. Tests use the development profile with optimization level 1 and
no debug information; third-party dependencies retain the optimized settings in
`Cargo.toml`.
Compilation and execution are separate steps, limited to 12 and 5 minutes, with
a 20-minute job limit. Artifacts contain verbose build logs and Cargo timings.
Media jobs reuse the pinned, decode-only FFmpeg build used by release packages;
its libraries are cached independently from Cargo.
The full DAC rate matrices run every Monday at 03:17 UTC or through the manual
`slow-tests` input. Master pushes populate caches for later pull requests.

Linux core and hardware acceptance checks use `ubuntu-24.04-arm`; release-mode
Apple Silicon acceptance is also a gate. Cargo caches are separated by job and
test group. Mac jobs use three workers; Linux jobs use four. The privacy scan runs on every PR.

The Vulkan backend and its stand-ins run on lavapipe with validation enabled on
`ubuntu-26.04-arm`. Its validation layers recognize `VK_KHR_load_store_op_none`;
Ubuntu 24.04's layers predate that extension. `VK_DRIVER_FILES` selects only
lavapipe's ICD, avoiding hardware driver discovery on the CPU runner.
Test output is uncaptured so a validation failure remains visible when its
callback aborts the process.

## Launcher

The launcher in `apps/adv-launcher` is a Tauri app with a Svelte front end.
Browser development on Windows x64 or macOS needs only Node.js 24 and the
pnpm version in `package.json`. From the repository root, run
`pnpm --dir apps/adv-launcher install --frozen-lockfile` and
`pnpm --dir apps/adv-launcher dev`. Open `http://localhost:5173/?game` for the
mock game or `?phone&game&cutout=hole` for touch controls. The browser
cannot exercise native pointer routing or composition. Run `pnpm check`,
`pnpm test` and `pnpm build` in the launcher directory.

With Python installed, `python tools/dev.py doctor` checks the browser tools
and `python tools/dev.py ui` starts Vite. For the native desktop window run
`python tools/dev.py doctor desktop` and `python tools/dev.py ui desktop`.

On Windows x64 install the Rust MSVC toolchain, Visual Studio C++ build tools,
CMake, LLVM and WebView2. Windows release builds use the regular per-user
application data directory. The debug build keeps its library, WebView2 profile
and caches under `hitode-dev` beside the executable. Cleaning that directory also
removes this development profile. To migrate a preview library, exit both builds
from the tray. Copy `library.json` and `covers` from the preview data folder to
the empty release folder before adding games. Keep the original until verified.

Windows runs registered x86 and x64 programs natively. The build excludes
Wine, the guest runtime and FFmpeg. From the checkout root, run
`pnpm --dir apps/adv-launcher build` followed by
`cargo build --locked -p adv-launcher --bin adv-launcher --release --features tauri/custom-protocol`
to embed the frontend in the executable. Omit `--release` for an isolated
desktop smoke test. Use the browser preview for the simulated overlay.

The NSIS installer offers current-user and all-users installations. In the
default Program Files directory the all-users install registers Hitode Save
Observer under LocalService. It runs the same image in service mode without a
webview and opens an ETW session only while a local player requests observation.
The launcher, game and Locale Emulator continue to run as the player. Per-user
and portable installs can still collect file candidates without elevation.
When ETW providers are unavailable, registry hints from paired saves and local
approvals remain usable. The installer checks the service state and reports
registration or startup failures. An unconfirmed stop blocks replacement
or removal. The uninstaller checks service removal and clears the current
user's login entry only if it still targets this installation and the
operation is not an update.

To check the live Windows event providers, run
`cargo test -p adv-launcher --lib live_etw_observes -- --ignored` from a
test account allowed to start ETW sessions. This writes a disposable file
and registry value. Also test a normal launch through the installed observer
and one without it. Check the coverage shown under tracked locations.
Run the built-in check as a standard user before and after temporary consent.
The check reports progress and the result in Hitode. Only the Windows consent
prompt should appear, including in a debug build. Write a loose slot beside
the test program and confirm it appears for local review even without ETW.
Start a main game without running the check. Cancel consent and confirm
directory observation works without another prompt on the next launch.
Repeat with consent, close and reopen the manager via the tray, and verify
the temporary helper is reused until exiting from the tray. Verify that
external detection and a working installed observer never trigger a prompt.
For a machine install, cancel removal at the running-app prompt and check
the service registration. Repeat to completion and verify it is removed.
A late attach or lost events must show incomplete coverage. Known backups
must remain available even after stopping the service mid-session.

For a Windows smoke test, use a disposable program that writes a slot under
`savedata`. Add it, copy the launch command and run it. Check the play session
and automatic backup. Close the library and verify its WebView2 processes exit.
Run the program directly, let it finish and reopen the library from the tray.
Check for one additional session, then test a second launch command with
Hitode already running. Confirm that switching saves is blocked while playing.
Use a test peer to check offline retries, location approval and conflict handling.

For paired play, register a disposable x86 program in its own folder. Pair a
second device and check that its catalog starts empty. On Windows open the
game settings, choose the paired device and send the program. At the receiver
open the PC library in sync settings. Check on-demand launch, pause a full
download, restart and resume. Disconnect the PC and launch the retained copy.
A new edition requires an explicit update. Revoke the grant during a read
and verify that subsequent requests fail while existing local saves remain.
Run the large file-count check with
`cargo test -p adv-launcher --lib twenty_thousand_small_files -- --ignored`.

To test a writable local SMB share on Windows, enter the share name alone.
The test creates and removes a fresh subdirectory, runs an encrypted round
trip, then races eight conditional updates against the same head.

```powershell
$OutputEncoding = [System.Text.UTF8Encoding]::new($false)
Read-Host 'Local test share name' | cargo test --locked -p adv-launcher --lib windows_share_round_trip_and_concurrent_replacement -- --ignored --nocapture
```

For the Windows to Android regression, connect one authorized arm64 test device
and use the Android build environment below. Build the Android test executable
with `python tools/env.py android -- cargo ndk -t arm64-v8a --platform 29 test --locked -p adv-launcher --lib --no-run --message-format=json`.
Use the launcher test artifact's `executable` path for `<test-binary>`.
Start with an unused device directory and stop if creating it fails.

```sh
adb shell mkdir /data/local/tmp/hitode-lan
adb push <test-binary> /data/local/tmp/hitode-lan/receiver-tests
adb shell chmod 700 /data/local/tmp/hitode-lan/receiver-tests
cargo test --locked -p adv-launcher --lib windows_to_android_over_usb -- --ignored --nocapture
adb shell rm /data/local/tmp/hitode-lan/receiver-tests
adb shell rmdir /data/local/tmp/hitode-lan
```

The test uses temporary libraries, a loopback listener and a temporary ADB
reverse mapping. It pairs, interrupts and resumes a synthetic download, revokes
access, checks the retained copy and exchanges a save in both directions.
It also writes a separate encrypted save to the Windows repository and
checks that a third device can retrieve it without changing the desktop save.
Test Wi-Fi discovery and platform credential storage separately.

To keep builds on the checkout drive, set these in PowerShell before installing
dependencies. The paths apply to child processes of this shell.

```powershell
$cache = Join-Path (Get-Location) 'target/dev/cache'
New-Item -ItemType Directory -Force "$cache/tmp" | Out-Null
$env:TEMP = $env:TMP = "$cache/tmp"
$env:CARGO_TARGET_DIR = "$cache/target"
$env:npm_config_store_dir = "$cache/pnpm"
$env:npm_config_cache = "$cache/npm"
$env:GRADLE_USER_HOME = "$cache/gradle"
$env:ANDROID_USER_HOME = "$cache/android"
$env:SCCACHE_DIR = "$cache/sccache"
```

Keep the Android debug key in a persistent location if you want to update an
installed development build across cache cleanups. Use JDK 21 for Android and
leave the legacy `ANDROID_SDK_HOME` unset when using `ANDROID_USER_HOME`.

`python tools/dev.py gate` runs the CLI and broker tests. On Windows it also
runs `tools/check.py --all`, Clippy and tests for `adv-pe`, `adv-report`,
`adv-codepage` and the native launcher. On Apple silicon it runs
`tools/check.py --ci`. Use `gate android` to include Android Clippy for the
launcher and runner. On macOS, CI skips the frontend when it is unchanged
and dependencies are absent. Check both `passed` and `skipped` in `gate --json`.
The Windows gate checks cover cache hits and cleanup without a GPU. On Windows
with a Vulkan device, run the full cover upscaling test with
`cargo test -p adv-launcher --lib upscales_caches_and_serves_low_res_cover -- --ignored`.

`rust-toolchain.toml` sets the Rust version for development, CI and releases;
rustup installs and selects it.
See [development sessions](investigation.md#development-sessions) for
`devices`, `use`, `up`, live controls, recording, triage and JSON output.

Native game builds use `media` and need FFmpeg. For desktop development on
Apple silicon use `python3 tools/dev.py ui mac` or run Tauri directly:

```sh
pnpm --dir apps/adv-launcher install --frozen-lockfile
cd apps/adv-launcher
FFMPEG_DIR=<ffmpeg> LIBCLANG_PATH=<libclang dir> pnpm tauri dev
```

`pnpm tauri build` builds a release.

Set `ADV_WINE_DIST` to the complete stripped Wine installation, including its
prefix template and identity tables, when building a playable launcher. Cargo
generates one solid XZ archive with a file-length manifest and content identity, without storing host paths.
The player expands them once under its private application data before the first
game, on a background thread. macOS, iOS and Android use the same files and code;
source-only checks may omit the distribution, but game startup then reports the
missing build input.
When generating a mobile Cargo wrapper below, set `ADV_WINE_DIST` at that step;
the wrapper carries it through Xcode's restricted build environment.

Build local launcher packages with one command:

```sh
python3 tools/macos/package_launcher.py all                 # mac, ios and android
python3 tools/macos/package_launcher.py android --install   # build and install on the phone
```

- Name one or more of `mac`, `ios` and `android`, or `all`. Packages land in `target/package/<platform>/`: an ad hoc signed `Hitode.app`, a development signed `Hitode.ipa`, and an aligned `Hitode.apk` signed with the SDK debug key.
- Every input is checked before compiling. Unset `ADV_WINE_DIST` downloads the pinned Wine build into `target/wine` once. The tool refreshes the `build.py` wrapper for each platform so it carries Wine, sets `LIBCLANG_PATH`, uses `sccache` when installed and installs the launcher packages when missing.
- Android finds JDK 21, the SDK and the NDK the Gradle project names, from `JAVA_HOME`, `ANDROID_HOME` and `NDK_HOME` or their Homebrew locations. A development-signed iOS package needs `APPLE_DEVELOPMENT_TEAM`.
- `--install` uses the only connected device of each platform; `--install DEVICE` names it for one mobile platform.
- A debug-signed APK cannot update a release-signed install. `--side-by-side NAME` suffixes the application ID with `NAME`, so the APK installs as a separate app beside the release.
- `-- COMMAND` with one platform prepares the same environment and runs `COMMAND` in `apps/adv-launcher` instead of the standard build.

For a macOS release, run `python3 tools/macos/build.py --ffmpeg-only`, then put its printed wrapper folder first on `PATH` and run `pnpm tauri build --target aarch64-apple-darwin --bundles app,dmg`. The wrapper selects the static FFmpeg, remaps build paths and strips release debug records. Preserve a separate dSYM when needed, and run `strip -x` on the bundled executable before its final signature to remove local symbols. The bundle is signed ad hoc with Hardened Runtime and only the `allow-jit` entitlement. The version comes from `package.json`, and must match the Cargo workspace version.

## NAS save repository

Use the [Compose project](../tools/nas/compose.yaml) on a Linux NAS with
Docker Compose, an amd64 or arm64 CPU and a persistent local filesystem
supporting file locks and extended attributes. It runs VersityGW on a
single volume. Run one writer service per volume.

1. Prepare a PEM certificate chain and its private key outside the checkout.
   Use a hostname covered by the certificate and trusted by each client.
   Set `HITODE_NAS_CERT` and `HITODE_NAS_KEY` to their absolute file paths.
2. Generate a separate secret outside the checkout with
   `(umask 077 && openssl rand -hex 32 > player.secret)` in a new private
   directory. Set `HITODE_NAS_SECRET` to the absolute path of this file.
3. Set `HITODE_NAS_BIND` to the NAS's private IPv4 address for LAN access.
   The default exposes the service only on the NAS loopback interface.
   Run `docker compose -f tools/nas/compose.yaml up -d --build` from the
   checkout. Use [the S3 settings](configuration.md#launcher-runtime-and-library-settings)
   on the clients.

The player account can list the bucket and read and write objects. It cannot
delete objects or change bucket policy. Protect the account like a write key.
Back up the entire `saves` volume while the service is stopped. Keep the
secrets separately. `docker compose down -v` removes the volume.

For a disposable gateway test, use a certificate covering `127.0.0.1` and
listen on loopback port 7443. On Windows, pipe the test secret on the first
line followed by the test CA in PEM to
`cargo test --locked -p adv-launcher --lib nas_conditional_writes_and_encrypted_relay -- --ignored --nocapture`.
The test scopes trust to that client, creates a random prefix, exercises
conditional writes and exchanges encrypted saves. It leaves test objects in
the disposable volume.

## Native GPU tests

Run `python3 tools/gpu_test.py host` for the Metal or Vulkan conformance suites.
Run `python3 tools/gpu_test.py android --suite adv-dx:adv_dx generated_fixed_shader_matches_cpu_pixels_and_damage`
for the fixed-function shader comparison on the selected Android device. Set
`ANDROID_NDK_HOME` to the NDK and use `ANDROID_SERIAL` when selecting among devices.
The tool copies the package's `tests/fixtures` to the device and names the copy in
`ADV_TEST_FIXTURES` for tests that read fixture files.

## macOS release package

The release links a decode-only FFmpeg statically, so the app bundle carries no third-party dylibs.

```sh
python3 tools/macos/build.py
python3 tools/macos/package.py
```

- `build.py` downloads the FFmpeg source pinned in `tools/macos/ffmpeg.json`, checks its SHA-256 and builds only the listed demuxers, decoders and parsers. It writes `target/macos/adv-run` and `build.json`, with the log under `target/scratch/macos-package/`.
- `package.py` writes `target/macos/ADV.app`, or another new folder under `target` given with `--output`. It checks the load commands and the build record, signs with Hardened Runtime and the `allow-jit` entitlement only, and adds licenses, source locations and checksums.
- The default signature is ad hoc. For distribution, set `ADV_CODESIGN_IDENTITY` to a Developer ID and pass `--notary-profile` with a notarytool profile stored in the keychain. Keep both out of the repository.
- To add a format, update `ffmpeg.json` and the decode tests together, rebuild FFmpeg and build with `tools/dev.py`, which relinks a changed `FFMPEG_DIR`. Release builds never fall back to Homebrew libraries.
- `python3 -m unittest discover -s tools/macos` tests the scripts without building FFmpeg.

The runner inside the bundle takes the usual arguments:

```sh
target/macos/ADV.app/Contents/MacOS/adv-run --wine <distribution> --audio \
  --data-dir target/investigations/<topic>/data "$ADV_SAMPLES/<game>/<game>.exe"
```

## Android launcher

For development on Windows x64 or Apple silicon, install the launcher
dependencies above, Rust with the Android target, cargo-ndk and the SDK,
NDK and JDK listed below. Put the SDK platform tools on PATH. On Windows,
set `LIBCLANG_PATH` to the LLVM bin directory containing `libclang.dll` and
`FFMPEG_DIR` to an Android FFmpeg prefix with `include/`, `lib/` and `build.json`:
the extracted `android-ffmpeg` artifact of a release workflow run, while GitHub
keeps one, or the `target/android-ffmpeg/*/install` folder that
`python3 tools/macos/build.py --android` builds on Linux. WSL works: run it from
a copy of `tools/macos` with the Linux NDK in `ANDROID_NDK_HOME` and its
`toolchains/llvm/prebuilt/linux-x86_64/bin` on PATH, and copy the prefix out.
On macOS, leave `FFMPEG_DIR` unset to build the pinned Android libraries locally.
These commands use the same Wine input as local packaging.

```sh
python tools/dev.py doctor android
python tools/dev.py build android
python tools/dev.py ui android
```

`build android` builds a debug-signed APK and checks its alignment and assets.
`ui android` starts Tauri and Vite with a single connected Android arm64 device
and forwards its port 5173 over USB. Disconnect other devices and emulators
first. `--serial` verifies the connected device for this command.

Both commands use the application ID `org.hitode.launcher.dev` and set
Cargo's dev optimization level to 2 unless
`CARGO_PROFILE_DEV_OPT_LEVEL` is already set. Svelte and CSS edits go through
Vite. Native edits require a rebuild and restart.

To build the development APK, install it and play a game on the device's
screen, run `python tools/dev.py use android --exe <path on the device>` then
`python tools/dev.py up`. Add `--binary <debug-apk>` to skip the build, or use
`--app` to only open the launcher. See [Development sessions](investigation.md#development-sessions).
For a manual launch without the session tools, use the development package:

```sh
adb install -r <debug-apk>
adb shell am start -W -n org.hitode.launcher.dev/org.hitode.launcher.MainActivity
```

The Android app is the launcher built for Android. It needs Android SDK platform and build tools 36, NDK r28c or newer, JDK 21 and the `aarch64-linux-android` Rust target, with `JAVA_HOME`, `ANDROID_HOME` and `NDK_HOME` set. Like the iOS app, it links a decode-only static FFmpeg built from `ffmpeg.json`.

```sh
python3 tools/macos/package_launcher.py android
```

- `build.py --android` writes a `cargo` wrapper into `target/android-ffmpeg/bin` that sets `FFMPEG_DIR` and points bindgen at the NDK headers.

- The wrapper strips symbols and line tables from release binaries by default (override with `CARGO_PROFILE_RELEASE_STRIP=none` when keeping an unstripped Android library for `hitode_debug.py --adb`). Release workflow builds also enable fat LTO with one codegen unit while keeping execution, NT, graphics and media crates at `opt-level = 3`. The release APK is `src-tauri/gen/android/app/build/outputs/apk/universal/release/app-universal-release-unsigned.apk`. Sign it with `apksigner` and a keystore kept outside the repository, since `cargo clean` empties `target/`. Keep that keystore: only the same key can update an installed copy without losing its library and saves.
- Direct Tauri builds with `--debug` use the SDK debug key and the default Cargo dev profile. Use `tools/dev.py build android` for optimized native code.
- Gradle packages the Wine archive generated by Cargo as a stored asset and deflates the General MIDI bank. The app maps Wine directly from the APK and reads the bank through Android's asset manager. Other platforms embed the payloads in the binary.
- `python3 tools/android/check-apk.py <apk>` checks 16 KiB ELF and ZIP alignment and verifies the compression method of each payload.
- `tools/android/run-cpu-tests.ps1` runs the CPU tests on a device through adb. [tools/android/README.md](../tools/android/README.md) covers its options.

Install and start the signed **release** app:

```sh
adb install -r <signed apk>
adb shell am start -W -n org.hitode.launcher/.MainActivity
```

In the app, import a complete game folder, choose its `.exe` and code page, and tap the entry to start. The source folder is not modified.

## iOS launcher

The iOS app links a decode-only static FFmpeg built for iPhone arm64 from the same `ffmpeg.json` as the macOS release.

```sh
APPLE_DEVELOPMENT_TEAM=<team> python3 tools/macos/package_launcher.py ios
```

- Tauri's Xcode build passes only `HOME` and `PATH` on to Cargo, so `FFMPEG_DIR` cannot be set directly. `build.py --ios` writes a `cargo` wrapper into `target/ios-ffmpeg/bin` that sets it and strips release debug records. Both iOS executables also strip linker debug records on export.
- The IPA is `src-tauri/gen/apple/build/arm64/Hitode.ipa`. Install it with `xcrun devicectl device install app --device <udid> <ipa>`.
- Select game folders through Files to read them at their original locations, including outside the app's container. Directory access is restored from bookmarks after relaunch, and cloud files are downloaded before discovery and game launch. Games already in Documents through Finder or `devicectl device copy to --domain-type appDataContainer` are also read in place. Saves and registry stay in the app's private data directory.
- The AppIcon images are not committed. `python3 apps/adv-launcher/scripts/icons.py` writes them to `src-tauri/icons/ios/`; the Xcode build copies them into `gen/apple/Assets.xcassets/AppIcon.appiconset/` and fails when they are missing.

For TrollStore, install `ldid` (for example with `brew install ldid`) and run `python3 tools/macos/package_launcher.py ios --trollstore`. This writes `target/package/ios/Hitode-TrollStore.ipa` with `get-task-allow` and extended virtual addressing on the main executable and needs no Apple signing team. Install and launch it with JIT from TrollStore.

## Local output

Before distribution, run `python3 tools/privacy/scan.py --artifacts <app> <apk> <ipa> <licenses.zip>`.
This scans binary contents and nested archives for local build paths; mount a DMG and pass its mounted directory too.
Release Cargo wrappers and JIT helper builds remap checkout and toolchain paths, including when Xcode invokes Cargo directly. The storage plugin's Swift source uses a stable source location for runtime diagnostics.

Build and run output stays under the ignored `target/` folder. Each worktree uses its own `target`, so builds do not wait on each other's Cargo lock or replace a binary another run is using. [investigation.md](investigation.md) describes where runs and analysis output go.
