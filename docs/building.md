# Building

Run commands from the repository root. On Windows, replace `python3` with `python`.

| Goal | Command |
|---|---|
| [Browser preview](#launcher) | `pnpm --dir apps/adv-launcher dev` |
| Desktop launcher | `python3 tools/dev.py ui desktop` |
| [Installable apps](#installable-apps) on Apple silicon | `python3 tools/macos/package_launcher.py mac` (or [`android`](#android-launcher), [`ios`](#ios-launcher), `all`) |
| Build the [command-line runner](#command-line-runner) | `cargo build --release -p adv-run` |
| Run [matching tests](#tests) | `cargo test -p CRATE FILTER` |

## Requirements

- Install Python 3 and rustup. The repository pins Rust in [rust-toolchain.toml](../rust-toolchain.toml).
- For the launcher, install Node.js 24 and the pnpm version in [package.json](../apps/adv-launcher/package.json).
- For video, use FFmpeg 8 for the target architecture and libclang for bindgen.
  On macOS, install Xcode command line tools and run `brew install ffmpeg@8`.
  [tools/env.py](../tools/env.py) detects `FFMPEG_DIR` and `LIBCLANG_PATH`.
- Differential tests need CMake for Unicorn.

After cloning, install the commit hook and any launcher dependencies you need.

```sh
python3 tools/check.py --install-hook
pnpm --dir apps/adv-launcher install --frozen-lockfile
```

## Launcher

For browser development, open [the mock game](http://localhost:5173/?game)
or [the touch preview](http://localhost:5173/?phone&game&cutout=hole).
Use a native build to test input routing and composition.

Run `python3 tools/dev.py doctor desktop` to check your setup.
On Windows x64, install Rust MSVC, Visual Studio C++ build tools, CMake, LLVM
and WebView2. The Windows launcher supports library development only. Cleaning
the target directory deletes its `hitode-dev` profile.

### Installable apps

On Apple silicon, the packaging script checks prerequisites, builds static
FFmpeg and writes packages under `target/package/`. Choose one or more platforms
or `all`. Automatic Wine downloads require Python 3.12+ or a version with tar
extraction filters. To use your own Wine build, set `ADV_WINE_DIST` to a complete
stripped installation with the prefix template and identity tables before packaging.

| Platform | Output | Signing |
|---|---|---|
| `mac` | `mac/Hitode.app` | Ad hoc |
| `ios` | `ios/Hitode.ipa` | Apple development team |
| `android` | `android/Hitode.apk` | SDK debug key |

Use `--install` for the only connected device or `--install DEVICE` for a specific
mobile device. With one platform, `-- COMMAND` runs a custom command in
`apps/adv-launcher` with the same build environment.

Release CI and the local packaging script run [compact.py](../tools/wine/compact.py)
on the pinned Wine distribution. It removes trailing COFF tables from eligible
PE32 images, checks section contents and updates PE checksums and identity
hashes. An explicit local `ADV_WINE_DIST` passes through unchanged.

Cargo groups related files into independent XZ streams in one `wine.xz` asset.
It shares the verified archive and block index under `$CARGO_HOME/hitode/wine`
across targets and embeds file names, lengths, dependencies and SHA-256 digests
in the launcher.

Before first use the player validates every stream on a background thread.
It keeps startup modules, host DLL originals, common device dependencies, Unix
libraries, NLS, identity tables and prefix resources available. It also keeps
`imm32`, `windowscodecs`, `devenum`, `winegstreamer`, `mf`, `d2d1` and their
static dependencies ready so first input, image transitions and video playback
can use them without synchronous extraction. Other modules start as sparse
files with their final length and no read permission. The player batches
predicted imports and recent module uses by block. A cold open
prepares the missing image and its dependencies, checks each compressed block
and output file, and grants read access on the same inode. A failed write
discards partial data and restores the sparse file for retry. Sessions update
module history before releasing the game lease. Background writers serialize
access to the history file and save the latest completed sessions.
No page fault or ordinary file read runs a decoder. The installation stays
locked for the process lifetime. At the next process start, a cache over
80 MiB can reclaim cold files toward 70 MiB, keeping startup files and the
requested working set.

The build compresses large ABI tables individually and verifies the round trip.
Each table retains its decoded text after first use for records that borrow it.

The build compresses precompiled upscale shaders by model and verifies the
round trip. Upscaling releases decoded shader data after pipeline creation.

Static FFmpeg uses separate function and data sections so the linker can
discard unused code without changing the decoder selection.

## Android launcher

On Windows x64 or Apple silicon, install JDK 21, Android SDK platform and
build tools 36, [the project's NDK](../apps/adv-launcher/src-tauri/gen/android/app/build.gradle.kts),
`cargo-ndk` and the `aarch64-linux-android` Rust target. Set `JAVA_HOME`,
`ANDROID_HOME` and `NDK_HOME`. Put the SDK platform tools on `PATH`.

On macOS, leave `FFMPEG_DIR` unset for the pinned build. On Windows, set
`LIBCLANG_PATH` to LLVM's `bin` directory and `FFMPEG_DIR` to an Android prefix
containing `include/`, `lib/` and `build.json`. Use the release workflow's
`android-ffmpeg` artifact or build it on Linux or WSL with the Linux NDK in
`ANDROID_NDK_HOME` and `python3 tools/macos/build.py --android`. Copy
`target/android-ffmpeg/*/install` to Windows.

```sh
python3 tools/dev.py doctor android
python3 tools/dev.py build android    # Build and check the development APK
python3 tools/dev.py ui android       # Connect one arm64 device over USB
```

Development builds use `org.hitode.launcher.dev`. For a local release build on
Apple silicon, run `python3 tools/macos/package_launcher.py android --install`.
Use `--side-by-side NAME` to keep a release-signed copy installed. Updates
require the same signing key, so keep your keystore outside the repository.

Android releases use packed relocations with Android RELR tags for API 29.
Before signing, CI uses [split_symbols.py](../tools/android/split_symbols.py)
to check the tags, save a debug companion and verify loaded sections,
symbols and line tables. It recompresses deflated entries with `zipalign -z`.

Check APK alignment and assets with `python3 tools/android/check-apk.py APK`.
See [Android tests](../tools/android/README.md) and
[device sessions](investigation.md#development-sessions).

## iOS launcher

Install Xcode and the `aarch64-apple-ios` Rust target. Set
`APPLE_DEVELOPMENT_TEAM` to your team ID.

```sh
python3 tools/macos/package_launcher.py ios --install
```

For TrollStore, install `ldid` and run
`python3 tools/macos/package_launcher.py ios --trollstore` without a team.
Install `target/package/ios/Hitode-TrollStore.ipa` through TrollStore and
launch with JIT. See the [iOS guide](ios.zh-CN.md).

The `build.py --ios` Cargo wrapper carries `FFMPEG_DIR` and the release strip
and debug settings through Xcode. CI sets `CARGO_PROFILE_RELEASE_STRIP=none`
for the app to keep function names in the symbol archive.

Both iOS release targets enable dead code stripping and make Rust symbols
local at link time. CI saves both linked images for `atos`, removes local
symbols from the installation copies and verifies matching UUIDs before signing.

## Command-line runner

Use `adv-shell/gpu` for Metal or Vulkan and `adv-shell/media` for FFmpeg video.
On Apple silicon, build with both features as follows.

```sh
python3 tools/env.py mac -- cargo build --release -p adv-run --features adv-shell/gpu,adv-shell/media
target/release/adv-run --help
```

Dynamic builds need FFmpeg on the library search path. For Android arm64,
`python3 tools/dev.py build runner` builds `target/aarch64-linux-android/debug/adv-run`.
Use `--headless` with device paths for `--wine`, the executable and a writable
`--data-dir`. For a window, use `build screen` and `up --runner`.
Set `FFMPEG_DIR` to the Android prefix for video in either runner.

## macOS release package

For the launcher app and DMG, run the following on Apple silicon.

```sh
python3 tools/macos/package_launcher.py mac -- pnpm tauri build --target aarch64-apple-darwin --bundles app,dmg
```

Release CI keeps the linked executable for symbolication and verifies its UUID
after stripping local symbols. It uses `libdeflate-gzip` for the macOS update
archive and compares the decompressed tar stream with the original before signing.

These commands package the standalone runner as `target/macos/ADV.app`.

```sh
python3 tools/macos/build.py
python3 tools/macos/package.py
```

The runner uses ad hoc signing by default. For distribution, set
`ADV_CODESIGN_IDENTITY` and pass `--notary-profile PROFILE` to `package.py`.
Keep signing credentials in the keychain. See [Releasing](maintaining.md#releasing).

## Tests

Choose the [verification scope](../CONTRIBUTING.md#verifying-a-change) first.
Use a test name or module path for `FILTER`. See [test overrides](configuration.md#environment-variables).

| Scope | Command |
|---|---|
| Matching Rust tests | `cargo test -p CRATE FILTER` or `cargo nextest run -p CRATE FILTER` |
| Full Rust crate | `cargo test -p CRATE` |
| Launcher frontend | Run `pnpm check`, `pnpm test` and `pnpm build` in `apps/adv-launcher` |
| Python tools | `python3 -m unittest discover -s tools/FOLDER` |
| Media | `cargo test -p adv-device --features media FILTER` |
| Direct3D 9 | `cargo test -p adv-dx --features gpu FILTER` |
| AArch64 differential tests | `tools/cpu/arm64-check.sh REF` |
| Host checks with Android Clippy | `python3 tools/dev.py gate android` |

For batched changes, preview `python3 tools/check.py --affected --dry-run`,
then drop `--dry-run` to check changed crates and their consumers. Use
`--base REF` to override `origin/master` and `-p PACKAGE` for extra consumers.
Workspace tests build the launcher and need FFmpeg.

Game tests use `ADV_SAMPLES`. Wine tests need a complete stripped installation
in [`ADV_WINE_DIST`](configuration.md#environment-variables) and
`i686-w64-mingw32-gcc` on `PATH` for [probes](../tools/wine/probes.py).
DWARF tests also need the adjacent unstripped `wine11-sse-dist` directory.

## Native GPU tests

Run on a host with an available GPU device.

```sh
python3 tools/gpu_test.py host
python3 tools/gpu_test.py android --suite adv-dx:adv_dx generated_fixed_shader_matches_cpu_pixels_and_damage
```

Android needs `ANDROID_NDK_HOME`. Set `ANDROID_SERIAL` to select a device.

## Wine media distribution

To rebuild Wine 11.0, use an i386-capable Linux host with MinGW and i386
FreeType development files. The [build script](../tools/wine/build-media.sh)
patches `SOURCE` in place. Use a fresh `OUTPUT` directory for the prefix.

```sh
tools/wine/build-media.sh SOURCE BUILD DIST STRIPPED_DIST
tools/wine/prefix-template.sh DIST/usr/local OUTPUT
```

Install `OUTPUT` at `share/hitode/prefix` in both installations. Append
`d3d10` to the first command to update only the two D3D10 modules in an
existing build. To regenerate identity tables separately, run
`python3 tools/wine/identity.py DIST STRIPPED_DIST`.

With `ADV_WINE_DIST` set, verify media playback and MIDI on the test host.

```sh
cargo test --release -p adv-runtime --features gpu,media --test wine_media
cargo test --release -p adv-runtime --test wine_midi --test wine_dmusic
```

## Text reader DLL

Pinned Wine includes `LunaHook32.dll`. Rebuild it only when updating
[the adapter](../tools/text_reader/CMakeLists.txt) or LunaHook. Use an x86
MSVC developer prompt with Ninja and CMake 3.20+. Set `LUNATRANSLATOR` to
[the pinned checkout](https://github.com/HIllya51/LunaTranslator/tree/1cafa7beee2548a8ad82ff26151bab092378fc88)
and `ADV_WINE_DIST` to an independent copy of the complete stripped installation.

```bat
python tools/fixtures/check_hcode.py "%LUNATRANSLATOR%"
cmake -S tools/text_reader -B target/scratch/text_reader -G Ninja -DCMAKE_BUILD_TYPE=Release "-DLUNAHOOK_ROOT=%LUNATRANSLATOR%/src/NativeImpl/LunaHook"
cmake --build target/scratch/text_reader
cmake --install target/scratch/text_reader --prefix "%ADV_WINE_DIST%"
```

On the test host, point `ADV_WINE_DIST` at that installation and run
`cargo test -p adv-shell --lib subtitles`. For upstream updates, check the
character tables, license, `upstream_revision` and modification notice.
Include the GPLv3 license, attribution and adapter sources in
`share/hitode/licenses/LunaHook/`. Publish the distribution with its
LunaTranslator source archive and update [the Wine pin](../tools/release/wine.json).

## Local output

Keep builds and [run output](investigation.md#local-output) under `target/`.
Before distribution, scan packages and licenses with
`python3 tools/privacy/scan.py --artifacts APP APK IPA LICENSES.zip`.
Mount DMGs and include their mounted directories in the scan.

## Checking Windows guest architecture parity

The existing runner is the i386 baseline. Reading an AMD64 PE32+ header, executing
a freestanding function, or cross-compiling the launcher does not establish
that it runs Windows x64 games. Here AMD64 describes the *guest*: it does not
select an x86-64 host backend. Use the same runner and ordinary game-launch path
for both guest builds; a platform Wine installation is not a substitute.

When extending the guest architecture, build both versions of small
redistributable guest probes from the same sources where possible. Compare
guest-visible return values, file contents, exception results and callbacks,
not internal pointer values or elapsed wall time. Use a Windows reference or a
separately validated ABI oracle for architecture-specific expectations. Use
`tools/cpu/test-mov16-native.ps1`, `tools/cpu/test-segment-native.ps1`
and `tools/fixtures/build-pe-padding-native.ps1` as examples of native
sampling. They target the old guest: the AMD64 probe must be built as a
64-bit application and run on native Windows x64, not under WoW64. Hash
the executable; run those exact bytes on Hitode, compare deterministic
output to the native run, and record the Windows build. Neither an ELF
probe using the Microsoft calling convention nor two matching emulator
results establishes Windows behavior.

For an import-free calculation on x86-64 Linux with GCC and GNU binutils,
the manual probe verifies the native result and that the PE contains the
same executable code. It reports the generated PE's SHA-256:

```sh
python3 tools/cpu/win64_abi_probe.py --calculation score_sum
python3 tools/cpu/win64_abi_probe.py --calculation score_sum --adv-run path/to/adv-run
```

`weighted_score` and `clip_coordinates` are additional calculation choices.
Native results are 76, 18 and 13 for `score_sum`, `weighted_score` and
`clip_coordinates`, respectively. Passing `--adv-run` requires the exact
guest result and a fresh success report. An unsupported instruction is a
guest failure, not a passing probe. Keep the same PE hashes when comparing
two runner builds, since compiler output can vary by toolchain.
This optional check does not run in CI.

If the runner lives on another host, transfer the authored PE without rebuilding
it. Set `BUILD_SHA256` to the digest printed by the builder, not a digest
calculated from the received file. For `score_sum` on a target with Python 3,
an existing `adv-run`, and `shasum`:

```sh
fixture=win64_score_sum.exe
printf '%s  %s\n' "$BUILD_SHA256" "$fixture" | shasum -a 256 -c - || exit 1
work=$(mktemp -d) || exit 1
status=0
adv-run --headless --backend interpreter --exe "$fixture" --seconds 3 --report "$work/report.json" || status=$?
python3 tools/cpu/win64_abi_probe.py --calculation score_sum \
    --check-result "$fixture" "$BUILD_SHA256" "$work/report.json" "$status"
```

The checker only reads the fixture and recorded result; it does not start a
process or require the x86 compiler. Use a fresh report directory for every
run: the report describes the observed entry, exit and instruction count,
but does not itself identify the fixture by digest.

To collect a native Windows reference for the authored `score_sum` probe,
copy the `target/win64_score_sum.exe` produced above to a native x64 Windows
machine, along with the SHA-256 printed by the build. In 64-bit PowerShell,
compare the digest before running those exact bytes:

```powershell
$expectedHash = 'paste the build SHA-256 here'
$exe = (Get-Item -LiteralPath .\win64_score_sum.exe).FullName
if ((Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash -ne $expectedHash) {
    throw 'Fixture SHA-256 differs from the build'
}
$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
if ($cpu.Architecture -ne 9 -or -not [Environment]::Is64BitProcess) {
    throw 'A native x64 Windows host and 64-bit PowerShell are required'
}
Get-CimInstance Win32_OperatingSystem | Select-Object Caption, BuildNumber
$probe = Start-Process -FilePath $exe -PassThru
if (-not $probe.WaitForExit(5000)) {
    $probe.Kill()
    throw 'score_sum did not exit within five seconds'
}
"score_sum process exit: $($probe.ExitCode)"
if ($probe.ExitCode -ne 76) { throw 'Expected native process exit 76' }
```

Record the actual Windows build, digest and exit value. A Linux oracle result
is not a Windows run. Even a matching native result verifies this calculation,
not Wine startup or title compatibility.

The authored Win64 fixtures follow the same native-sampling rule as the
Win32 probes: sample those exact hashed bytes on native Windows x64 once,
freeze the SHA-256 values and process exits, then compare Hitode on a
supported AArch64 host with that frozen table. Hitode does not need to run
on Windows for this comparison. The frozen oracle is
`tools/cpu/win64_windows_oracle.py`. It includes the integer ABI pair, the
GCC calculation images, the JIT calculations, the ISA flags probe, the
Clang compiler probes and the import pair. Native Windows Server 2022
build 20348 exited 0, 73, 76, 18, 13, 78, 27, 88, 1073749888, 76, 18, 13,
5741548, 0, 1, 56, 136 and 47 for those executables, in that order.
`hitodelink.dll` is a companion image, not a process.

```sh
python3 tools/cpu/win64_windows_oracle.py --build
python3 tools/cpu/win64_windows_oracle.py --adv-run path/to/adv-run --require-jit
python3 -m unittest discover -s tools/cpu -p 'test_win64_windows_oracle.py'
```

`--build` rebuilds the fixtures and requires the frozen hashes. The rebuild
needs the MinGW-w64 `kernel32` import library for the import pair.
`--output-dir` is resolved from the caller's working directory. `--fixtures`
accepts a transferred directory instead. With `--adv-run`, the interpreter
must report each executed guest exit equal to the frozen Windows process
exit. The JIT must do the same for the images the shared executor already
runs, including import-bearing images. A matching interpreter and JIT
result is not a Windows match unless each equals the frozen native exit.
The GCC `score_sum`, `weighted_score` and `clip_coordinates` images are
frozen Windows samples. Those GCC PEs contain `ENDBR64` and an import
directory. The interpreter and JIT must match the frozen Windows exits
76, 18 and 13. The integer ABI pair is also import-bearing; both backends
must match exits 0 and 73. The Clang compiler probes of the same
calculations remain import-free Hitode comparisons. The import-free
ISA flags probe covers `ENDBR64`, flag, shift, string, MXCSR and packed
converts; the interpreter and JIT must both match the frozen Windows
exit 1073749888. The import EXE ends with `ExitProcess`; keep
`hitodelink.dll` beside it. The interpreter and JIT must both match the
frozen Windows exit 47. This optional check does not run in CI.
A Windows `adv-run.exe` is still unavailable, so Hitode execution on
Windows stays untested.

The freestanding AMD64 console report distinguishes `time_limit`,
`instruction_limit`, `unsupported_instruction`, `memory_fault` and
`load_failure`. Each of those stops reports `guest_exit_code` as `null`
and a nonzero host process status. Limit reports keep the instructions
already retired.
The standalone stack can commit one adjacent page of its PE reserve after
a completed downward stack-pointer move. It does not retry access faults
or emulate Windows guard-page exceptions.

The interpreter and the AArch64 JIT share one AMD64 console loader and
executor: image mapping at the preferred base or a DIR64-relocated base,
TEB/PEB, static TLS, TLS callbacks, the entry frame, adjacent stack growth
and stop reporting. A relocatable EXE uses another free base when its
preferred range cannot be mapped.
The same executor runs cooperative guest threads for `CreateThread`, waits,
TLS and process exit. Each thread has its own TEB, stack and static TLS copy.
After a relocatable EXE rebase, the console layout entry is the loaded entry.
Builtin thunks also bind `_beginthreadex`, `_endthreadex`, `VirtualQuery`,
`GetModuleHandleExW`, `DisableThreadLibraryCalls`, vectored handlers,
condition variables, SRW locks and `InitOnceExecuteOnce`.
The JIT binds imports through that shared loader. A declined instruction
or unsupported call runs one interpreter step and then continues.

Software surfaces stay in the shared `adv-device` store. That store names
guest pixels with addresses wider than 32 bits. The 32-bit Wine fronts
convert those addresses and reject values outside a 4 GiB window. The AMD64
console installs no GDI, DirectDraw, Direct3D, DirectSound, DirectShow or
input fronts. A Wine64 session adapts those fronts onto the same store.
The Wine64 memory DC can select and restore bitmaps of their actual extent;
ordinary GDI pixel copies preserve source and destination offsets when clipped.
This does not implement arbitrary raster operations or physical-window presentation.
Solid GDI stock brushes use their actual colors for `PatBlt` and `FillRect`,
including hollow brushes and signed clipping. Pattern brush creation and
unsupported brush families and raster operations remain incomplete.
Wine64 DCs select fonts independently of bitmaps. Glyph outlines, ANSI and
Unicode metrics, wide run extents, memory fonts and horizontal `TextOutW`
use the shared text backend. The Wine64 ANSI default is code page 932.
Visible macOS sessions display MessageBox prompts as sheets. Dialog templates
and edit controls are separate and remain incomplete.
Virtual window drawing contexts now have matching release and paint lifetimes.
Destroying a window retires its contexts and software surface.
On macOS, omit `--headless` to run Wine64 with a native window. AppKit
dispatches input on the main thread. Window events, frame deliveries and
worker completion wake the same run loop. Pass `--audio` for DirectSound
playback through the host device. The Wine64 report includes the device
status, callback count and non-silent sample count when output is mounted.
Headless runs and runs without `--audio` advance playback on guest time.
A visible window alone does not establish that the guest has presented a frame.
The Wine64 Direct3D9 factory reports one virtual adapter and its current
software desktop mode. It does not enumerate physical adapters or promise
fullscreen display-mode switching.
Single-level software textures support dirty-region uploads from system
memory to a matching default-pool texture through `UpdateTexture`.
The windowed COPY swap effect composes translated regions into the virtual
client surface, preserving pixels outside the copied area. In-bounds scaled
copies use the shared linear GPU sampler when available. Clipped scaling
remains unsupported. The macOS window displays the latest presented frame.
DirectSound exposes cooperative level selection and one cached primary
buffer per device, with priority-gated classic format descriptions. Secondary
PCM uses the shared mixer for classic and extensible mono and stereo
formats. Direct primary playback and writes remain unsupported.

`adv-run --wine DIST` starts an AMD64 image when `DIST` holds a Wine64
tree (or `DIST/win64`). The shared `--backend` default is `jit` on
AArch64; `--backend interpreter` selects the interpreter. The block
engine keeps the interpreter for fallbacks, faults and re-entrant guest
callbacks. `--frames` stops after N presented frames. `--no-time-skip`
disables Wine64 startup and Ctrl time skip. `--no-code-cache` bypasses
the AMD64 disk code cache under `--data-dir/artifacts/amd64-code/v3`. Wine64 persists optimized blocks only. Each file combines the key and translated code. Older cache directories are ignored.
`--env NAME=VALUE` adds allowlisted Wine64 guest environment extras.
`--cdrom` mounts read-only disc images on Wine64; `--install-dir`
redirects `C:\Program Files` to a host folder. Streaming stores,
prefetch hints and common packed-pixel operations run in translated
blocks. The performance counter uses the same monotonic origin as the
shared tick counts and runs at 10 MHz.
Guest threads share the process synchronization device and handle cache.
SYSCALL and thunk entries still leave native slices
through the session dispatchers. The session relocates a builtin whose preferred base is
already taken and returns that module's Unix function table. Win32k
system calls from guest `win32u` go through the same GDI, user and
input fronts. In a macOS window, mouse input follows the D3D9 presentation
window. Clicks use client coordinates, while wheel events, `MSG.pt` and
`GetCursorPos` use guest screen coordinates. A lone guest thread can wait
in `GetMessage` until the host supplies input.
The freestanding console path remains `--headless --backend interpreter`
without `--wine`. Tests that need the Wine64 tree read `ADV_WINE64_DIST`.
Unset, they print `skipped`; that run is not a pass. Hashed probes cover
the file, GDI, DirectDraw, Direct3D 9, DirectSound, DirectShow and input
paths. Run each Wine64 probe in its own test process. The embedded server
accepts one prefix per process, including when tests run serially.
Each records its SHA-256 and does not freeze a Windows exit until those
exact bytes have one native Windows x64 sample. This host does not run
Hitode on Windows. These experimental probes do not establish complete
guest initialization or game compatibility.
The Wine64 mapped-file comparison uses retained file identities for newly
recorded section views, not display names. Bootstrap images and private ranges
without section provenance remain unsupported; the existing unmap service does
not yet release guest memory.
A null-base `MEM_RESERVE` request for read-write private data uses a separate
bounded address range and commits backing pages on demand. Overlapping commits
retain existing bytes and `MEM_RELEASE` frees the owned pages. Other allocation
profiles, decommit and executable protection are not part of this data service;
the existing committed-page quota is unchanged.
Wine64 C: file lookup walks the configured prefix, the read-only Wine
distribution and, for reads, the executable's directory as a read-only
game root, using case-insensitive name matching and directory-relative
non-symlink opens. Relative names with a live file directory handle
retain its scope; distribution and game roots remain read-only, and a
mutation of an existing game-root file copies it into the prefix first.
Unrooted relative names still use the existing prefix namespace; this
does not expose the host Z: drive.
Wine64 synchronization uses named Wine server objects for mutexes, semaphores,
ordinary non-APC timers and directory handles. Their non-alertable immediate
and bounded relative waits consult the server; indefinite unsignaled waits,
APCs, cross-thread scheduling and other legacy wait handles remain incomplete.
Basic timer queries report server state and remaining time for unset timers
and absolute deadlines. Relative deadlines require the server's monotonic
clock basis and are not supported by this query path.
The server-only synchronization contract can be run with a distribution that
contains the matching PE modules and Unix libraries; the server runs
in-process, so no host `bin/wineserver` binary is required. It is deliberately
ignored in the ordinary test suite and must be selected explicitly. Startup
errors preserve bounded server diagnostics instead of only reporting an
absent socket.

```sh
ADV_WINE64_DIST=DIST cargo test -p adv-runtime --lib live_server_mutex_semaphore_timer_contract -- --ignored
```

The single UI queue retrieves messages posted to its windows or to the
current thread. An empty PeekMessage leaves the output untouched. A
GetMessage with no matching message needs a blocking host event pump,
which this front does not yet implement. Physical input delivery and
window-procedure dispatch are not validated by this queue test. The current process
starts DPI-unaware; a supported Wine DPI context may be set once and queried
again. This is awareness state, not monitor scaling or a physical DPI measurement.

For independent public-API startup checks without game files, build the eight
authored x64 probes with MinGW-w64 and run them with an existing Wine64
distribution and a built Hitode CLI:

```sh
python3 tools/wine/win64_startup.py build target/win64-startup
python3 tools/wine/win64_startup.py run target/win64-startup --wine DIST --adv-run RUNNER
```

The probes check that both system tick counters and multimedia time advance,
and exercise mutex, semaphore, waitable timer, and case-insensitive global
atom behavior, suspended-thread resume, and overlapping commits of a
non-executable reserved region without losing existing bytes. Each case runs
in a fresh temporary data directory and prefix.
A stalled case times out without suppressing the others. Success requires a
Wine64 guest-exit report of 323 and host status 67. This is an authored
behavior contract, not a frozen native Windows result. Build and run may
be done on different hosts using the same eight files.

The AMD64 interpreter executes `MOV` to or from `CS`, `DS`, `ES`, `FS`, `GS`
and `SS`, which Wine64 `RtlCaptureContext` uses.

On supported AArch64 hosts, the AMD64 headless console accepts an
explicit `--backend jit` for import-bearing and import-free images, covering
8-bit through 64-bit register MOV and immediate MOV,
64-bit MOV between RBP and RSP, ADD RSP and SUB RSP with a sign-extended immediate, scaled LEA,
register MOVZX, MOVSX and MOVSXD,
canonical register or memory ADD, ADC, SUB, SBB, CMP, TEST, XOR, AND, OR, INC, DEC, NOT or NEG,
including 8-bit and 16-bit forms, sign-extended immediate forms, shifts and rotates by 1, CL or imm8,
IMUL, XCHG, BSWAP, CBW, CWDE, CDQE, CWD, CDQ, CQO, bit tests, bit scans, NOP and prefetch hints,
register CMOVcc, SETcc, CLC, STC, CMC, CLD and STD,
direct Jcc or JMP with 8-bit or 32-bit displacements, and register or memory JMP,
legacy register MOVSS, PXOR, XORPS, XORPD, PAND, ANDPS, ANDPD, POR, ORPS, ORPD, PANDN, ANDNPS or ANDNPD,
MOV, LEA, MOVZX, MOVSX, MOVSXD, CMOVcc, immediate stores, MOVNTI stores, XCHG, XADD, CMPXCHG and CMPXCHG8B with a canonical memory operand,
GS memory operands and GS LEA, absolute addresses, memory PUSH or POP, memory CALL,
one-operand MUL, IMUL, DIV and IDIV, three-operand IMUL with a memory source,
MOVSB through MOVSQ, STOS, CMPS and SCAS, including one element of a REP or REPNE form,
register PUSH or POP, immediate PUSH, LEAVE, direct, register or memory CALL,
RET or RET imm16, and prefix-free `CPUID` and `RDTSC`.
The shared loader binds `gs_base` to the TEB, so a GS dereference uses that
base. LEA ignores the GS base. A GS dereference still declines while
`gs_base` is clear.
A checked root return finishes execution. A declined instruction or
unsupported call runs one interpreter step on the same executor. An
instruction that the interpreter also rejects still stops as
`unsupported_instruction`.
`instructions` counts all retired guest instructions;
`native_instructions` counts native register, vector, control, `CPUID` and `RDTSC` steps. Memory transfers use native
address calculation followed by a checked guest access. Completed reads and writes appear
separately as `checked_read_instructions` and `checked_write_instructions` when nonzero.
Console JIT reports also include a `jit_stats` object with the runtime's existing
counters. `optimized_blocks` counts blocks compiled or promoted at the optimized
tier, not instructions retired there. `fallback_count` counts fallback events;
`interpreter_instructions` is a separate instruction count. These counters describe
that console run, not a native-only pass or a performance measurement of a game.
Interpreter, Wine64 and rejected-start reports do not include `jit_stats`.
The interpreter and default routing remain unchanged.

`python3 tools/cpu/win64_abi_probe.py --calculation jit_index` builds the
matching PE and checks the full 64-bit result on native x86-64 Linux.
Add `--adv-run path/to/adv-run` to require a JIT-capable AArch64
runner or its local wrapper. The `jit_index` and `jit_add` cases must
report guest exit 78 and 27 respectively; each retires four guest
instructions, three native.
The `jit_packed` case must report guest exit 88, with 14 retired guest
instructions and 13 native. The fixture writes only volatile XMM0-XMM5
and uses higher registers only as sources. Guest XMM registers start
at zero, so this checks dispatch and retirement, not vector values.
The seeded packed CPU test checks full vectors, including high destinations.

Paired compiler probes record interpreter and JIT results for the same
import-free PE. On x86-64 Linux with Clang and GNU binutils:

```sh
python3 tools/cpu/win64_compiler_probe.py
python3 tools/cpu/win64_compiler_probe.py --adv-run path/to/adv-run
```

The runner cross-compiles the existing C calculations with Clang and
builds authored RCX and RSP adjustment probes. Interpreter results are
76, 18, 13, 5741548 and 0 for `score_sum`, `weighted_score`,
`clip_coordinates`, `stack_frame` and `sse2_abi`. `adjust_rcx` returns
1. `adjust_rsp56` and `adjust_rsp136` return 56 and 136. An AArch64
runner or its QEMU wrapper is required for the JIT column. The RCX and
RSP adjustments, `weighted_score`, `clip_coordinates` and `stack_frame`
match the interpreter, as do `score_sum` and `sse2_abi` through interpreter
fallback. A pass requires the host status to equal the
low eight bits of the guest exit. `--require-jit` needs `--adv-run`.
The check writes `target/win64-compiler-probes/results.json` with
`complete` set only after every selected case finishes. This optional
check does not run in CI.

`python3 tools/scenarios/run.py run --adv-run BIN --wine DIST` checks
build-to-build guest outputs, not agreement with Windows. On a native
AArch64 host `tools/cpu/arm64-check.sh REF` checks execution results with
both the plain and strict judges. Keep failures separate from untested
guest or host combinations.

| Check in order | What must be observable |
| --- | --- |
| Image and address space | Keep i386 parsing and 32-bit wrap semantics. Load an AMD64 image at its preferred base above 4 GiB and at a different base; resolve imports and TLS; distinguish two addresses with equal low words. Section RVAs stay 32-bit; image VAs and PE32+ thunks do not. |
| CPU and machine | Exercise REX, register aliases, RIP-relative addressing, flags, control flow, integer and FP/SIMD state, `CPUID`, `RDTSC` and precise faults in the interpreter; compare the AArch64 translation path to it, including page changes and arithmetic across 4 GiB. Invalid instructions or missing services cannot count as successful exits. |
| ABI and process | Observe Windows x64 integer/vector arguments and returns, stack alignment, shadow space, stack arguments, preserved registers and callbacks. Exercise thread-local state, startup, Windows unwind tables, exceptions, thread switches, query, vectored handlers, condition variables and SRW locks without truncating pointers. |
| Wine and device fronts | Start the paired application through the normal CLI with the corresponding Wine PE modules and Unix libraries. Exercise files/registry, threads and waits, window messages, COM calls, drawing, input, audio and media; verify data as well as exit status. Record which Wine distribution was used and whether a test skipped. |
| Delivery and play | Test architecture selection in the distributed CLI and launcher; check coexistence of the two runtimes without changing existing i386 installations. On each supported host/front end run a reproducible scenario, then use the existing complete-chapter compatibility criterion with authorized content before claiming that title works. |

For a quick pre-change baseline, install the hook and run:

```sh
cargo test --locked -p adv-pe -p adv-cpu-core
cargo build --locked -p adv-run
cargo run --locked -p adv-run -- --help
```

These commands do not exercise a Wine process, native AArch64 code, a GPU or
a game. Record the commit, host architecture, toolchain, exact command, guest
image, runtime distribution and result for each acceptance run. Missing Wine
artifacts, unavailable device hardware (including macOS, iOS and Android),
skipped or synthetic-only tests are **not tested**, not passes. Run the
platform-specific commands below and the paired i386 regression scenarios
before making a parity claim.

### Wine64 loader components

On x86_64 Linux with MinGW, Flex and Bison, use
`tools/wine/build-ntdll64.sh WINE_SOURCE_ARCHIVE NEW_WORK_DIR` to build the
AMD64 PE and ELF ntdll pair against the same Wine 11.0 source pin. It uses a
fresh source tree without the i386 media patches and does not fetch inputs.
The outputs under `NEW_WORK_DIR/components` use Wine's architecture-specific
paths. This pair is for local loader checks, not a runnable Wine installation
or a substitute for the i386 distribution.

On an x86_64 Linux host,
`tools/wine/build-win64.sh WINE_SOURCE_ARCHIVE NEW_WORK_DIR DIST [JOBS]`
builds a Wine64 installation into an empty `DIST`. The recipe uses a fresh
tree without the i386 media patches. `DIST` receives `lib/wine/x86_64-windows`,
`lib/wine/x86_64-unix`, installed `share/wine` data when present, and, when
the build produces one, the Linux x86_64 `bin/wineserver`. The runtime server
runs in-process, so the external binary is inventory-only and is not required
to start a session. The result is the distribution `--wine` and
`ADV_WINE64_DIST` name. It does not replace the i386 player installation.

Before reporting success, the recipe checks for the AMD64 PE32+ `ntdll`,
`kernel32`, `kernelbase` and `win32u` modules and ELF64 `ntdll.so` and
`win32u.so`; when an external server is present it must also be an executable
ELF64 program. It writes the versioned
`share/hitode/win64-dist.json` manifest with the Wine source pin, guest
architecture, server host, and a sorted inventory of SHA-256 digests and
byte counts for the module directories, installed Wine data, and server.
Check a copied or unpacked local build without running any binaries:

```sh
python3 tools/wine/win64_dist.py verify DIST
```

Verification rejects missing, added, or changed files in that inventory,
links in the covered paths, and incorrect module architecture headers. It
checks the supplied manifest against the local bytes and source pin, not a
signature or independent proof of build provenance. For an older local
build without the versioned manifest, `python3 tools/wine/win64_dist.py
create DIST` checks and records its current bytes. This is a packaging
check, not a change to runtime admission or evidence that a game starts.

Use authored fixtures and license-verified open-source inputs, not proprietary
DLLs. The pinned Wine archive carries LGPL-2.1-or-later notices in LICENSE and
COPYING.LIB; its PE build also links Wine CRT and vendored musl and LibTomCrypt
components with their own notices. This local recipe does not redistribute the
outputs or its build tools. Before packaging any of the components, verify the
actual linked inputs and preserve their matching notices and source/build
materials as required by their licenses.

## AMD64 JIT differential tests and benchmarks

On x86-64 Linux with `aarch64-linux-gnu-gcc` and `qemu-aarch64`, run the unified
AMD64 differential and runtime suites against the reference interpreter and
legacy `RegisterJit`:

```sh
export QEMU_LD_PREFIX=/usr/aarch64-linux-gnu
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUNNER=qemu-aarch64

cargo test --locked --target aarch64-unknown-linux-gnu -p adv-cpu-a64 --test amd64_differential
cargo test --locked --target aarch64-unknown-linux-gnu -p adv-cpu-a64 --lib -- amd64
cargo test --locked --target aarch64-unknown-linux-gnu -p adv-runtime --lib -- win64::tests::jit_
```

On native Linux ARM64 (4 KiB host pages) or Apple Silicon macOS (16 KiB host
pages), drop `--target` and run the same suites plus release benchmarks:

```sh
cargo test --locked -p adv-cpu-a64 --test amd64_differential
cargo test --locked -p adv-cpu-a64 --lib -- amd64
cargo test --locked -p adv-runtime --lib -- win64::tests::jit_
cargo run --locked --release -p adv-cpu --example amd64_bench
cargo run --locked --release -p adv-cpu --example engine_bench
```

Set `ADV_AMD64_BENCH_SCALE` (percentage, default `100`) and
`ADV_AMD64_BENCH_WORKLOADS` (comma-separated names) to scope `amd64_bench`.
The `memory_span` workload copies four adjacent qwords per iteration.
Run `memory_window` for the same operations with contiguous backing.
The Win64 JIT tries to reserve the low 16 GiB on 64-bit Unix hosts.
Fresh mappings use demand-zero pages. Remapped pages are cleared before reuse.
A permission byte per 4 KiB guest page keeps read-only and watched pages
distinct even on hosts with larger pages. High addresses and failed
reservations retain the sparse path. Compare translated code bytes and
memory slow paths alongside hot median time.
The Wine64 surface adapter borrows contiguous readable rows from the same
window. Bulk writes check every page first. A watched destination goes
through the regular write path for code invalidation.

For Wine64 runs, `HITODE_WIN64_PROFILE=1` enables per-second timing and
a final JIT summary. Each interval reports execution-thread compilation
and installation time inside the JIT total. Background SSA work runs in
parallel and does not count toward that time.
`[win64-pacing]` measures wall time between consecutive guest presents
observed by the scheduler. It excludes startup before the first present,
serial resets and gaps in the sequence. It includes idle time and does
not measure display refresh. Percentiles use the most recent 4096
intervals in the reporting period. The count of intervals at least 50 ms
long and the maximum cover the entire period. The breakdown after the
maximum is for that interval alone. Compilation is included in JIT time
and upload measures D3D9 UpdateTexture calls.
`blend_iters` counts packed byte interpolation iterations completed by NEON.
`parallel_blend_iters` counts the subset submitted for parallel execution,
not the number of physical cores used. `batched_rows` counts complete rows
whose loop control was handled by the dispatcher. Tier percentages and
hotspots weight admitted visits by guest block length, including direct
links and loop iterations. A fault
or a skipped arm can reduce the actual work. Use the retirement counter
for exact work. `joined_regions` counts compiled loops and vector blocks
with an internal forward branch. `joined_visits` counts admitted visits to
these regions, including paths that exit at the first branch.
`body` measures generated bytes before out-of-line stubs, including the
profiling probe and exit code. `spill_slots` counts stack slots allocated
for spills. `mem` counts static accesses. Entries into host thunks are
counted separately from missed links.
Compare matching scene intervals and repeat timing runs with profiling off
when measuring end-to-end latency.

On an AArch64 host, compare both execution engines on identical 1280×720
SSE2 inputs. The `sse2-branch` case adds a short alternating path to
`sse2-constant` without changing the pixels. The `sse2-exits` case adds two
forward exits around the vector arithmetic. Each result reports the
median of 21 frames after 49 warmup frames. The benchmark verifies the
Win32 output against scalar arithmetic and the AMD64 output against Win32.

```sh
cargo run --locked --release -p adv-cpu-a64 --example pixel_bench
```

Check Win32 code generation stability on the host with:

```sh
cargo test --locked -p adv-cpu-a64 --lib -- translation_words_match_baseline
```
