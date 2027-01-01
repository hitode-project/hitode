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
and WebView2. Windows runs registered x86 and x64 programs natively without
Wine, the guest runtime or FFmpeg. Debug builds store their library, WebView2
profile and caches under `hitode-dev` beside the executable; release builds use
the per-user application data directory. From the repository root, run
`pnpm --dir apps/adv-launcher build` followed by
`cargo build --locked -p adv-launcher --bin adv-launcher --release --features tauri/custom-protocol`
to embed the frontend in the executable.

The NSIS installer offers current-user and all-users installations. In the
default Program Files directory, the all-users install registers the
`HitodeSaveObserver` service under LocalService to run the same image without a
webview and open ETW sessions on local launcher requests. Per-user and portable
installs still collect directory observations and offer one-time temporary ETW
consent per launcher process.

For Windows integration checks, run:

- `cargo test -p adv-launcher --lib live_etw_observes -- --ignored` (from an account allowed to start ETW sessions)
- `cargo test -p adv-launcher --lib twenty_thousand_small_files -- --ignored` (large paired library catalog)
- `Read-Host 'Local test share name' | cargo test --locked -p adv-launcher --lib windows_share_round_trip_and_concurrent_replacement -- --ignored --nocapture` (writable local SMB share)
- `cargo test --locked -p adv-launcher --lib windows_to_android_over_usb -- --ignored --nocapture` (paired Windows-to-Android handoff over ADB reverse after pushing the Android test binary to `/data/local/tmp/hitode-lan/receiver-tests`)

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
PE32 and PE32+ images, checks section contents and updates PE checksums and
identity hashes. An explicit local `ADV_WINE_DIST` passes through unchanged.

Cargo groups related files into independent XZ streams in one `wine.xz` asset.
It shares the verified archive and block index under `$CARGO_HOME/hitode/wine`
across targets and embeds file names, lengths, dependencies and SHA-256 digests
in the launcher.

Before first use the player validates every stream on a background thread.
It keeps startup modules, host DLL originals, common device dependencies, Unix
libraries, NLS, identity tables and prefix resources available. The media front
reads the original `evr.dll` during startup even when the game imports no video
modules. The player also keeps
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
80 MiB can reclaim cold files toward 70 MiB, keeping startup files, the
requested working set and verified files marked read-only by the guest.
With the [Win64 layer](#wine-media-distribution) installed the limits are 192 and
176 MiB. The player replaces damaged read-only cache entries before starting
Wine.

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

### Unified Win64+WoW64 distribution

To build a Wine 11.0 distribution with AMD64 (`x86_64-windows`, `x86_64-unix`),
WoW64 (`i386-windows` including `wineboot.exe` and `apisetschema.dll`), and
32-bit Unix (`i386-unix` including `win32u.so` and `ws2_32.so`) modules, use a
Linux `x86_64` host with `gcc` (with 32-bit `-m32` multilib support), `make`,
`flex`, `bison`, `patch`, `python3`, `strip`, 64-bit and i386 FreeType
development headers, `x86_64-w64-mingw32-gcc`, `x86_64-w64-mingw32-strip`,
`i686-w64-mingw32-gcc`, and `i686-w64-mingw32-strip`. Fetch the pinned source
archive from [wine.json](../tools/release/wine.json) and run
[build-win64.sh](../tools/wine/build-win64.sh) into a new work directory and an
empty, non-symlink output directory.

```sh
python3 tools/release/fetch_wine.py OUT source
tools/wine/build-win64.sh OUT/wine-11.0.tar.xz WORK DIST "$(nproc)"
```

By default `build-win64.sh` applies `tools/wine/patches/*.patch`, configures
both `--enable-win64 --enable-archs=x86_64,i386` and a companion scalar-SSE
i386 build (supplying `i386-windows/wineboot.exe`, `apisetschema.dll`, and
`lib/wine/i386-unix/*.so`), preserves unstripped binaries under
`WORK/debug-dist` for [identity.py](../tools/wine/identity.py), strips debug
information from staged PE and ELF files, generates `share/hitode/prefix` with
[prefix-template.sh](../tools/wine/prefix-template.sh), and writes
`share/hitode/win64-dist.json` with [win64_dist.py](../tools/wine/win64_dist.py).
Pass `--win64-only` for a standalone `x86_64` build, or use
[build-ntdll64.sh](../tools/wine/build-ntdll64.sh) for a loader `ntdll`
component pair. Both build scripts refuse non-Linux `x86_64` hosts before
starting a build.

Verify a staged Win64 or unified Win64+WoW64 distribution on any host without
executing its binaries:

```sh
python3 tools/wine/win64_dist.py verify DIST
python3 tools/wine/win64_dist.py verify --layout unified --require-prefix-template DIST
```

Test a unified distribution next to the i386 one that the player bundles:

```sh
ADV_WINE_DIST=DIST ADV_WINE_BUNDLED_DIST=I386_DIST \
  cargo test -p adv-runtime --features gpu,media --test win64
```

The default player bundles i386 and offers the Win64 layer as a download.
With a unified `ADV_WINE_DIST`, the player can run both architectures out of
the box. A separately installed Win64 layer takes precedence until removed.
To build that layer, install the [x64 text reader](#text-reader-dll) into the unified
distribution first, then refresh its manifest and pack the layer:

```sh
python3 tools/wine/win64_dist.py create --layout unified --require-prefix-template DIST
python3 tools/wine/win64_dist.py pack-x64 DIST OUT
```

`OUT/hitode-wine-x64-<version>.tar.xz` holds what the i386 distribution lacks:
`lib/wine/x86_64-windows`, `lib/wine/x86_64-unix`,
`share/hitode/identity/x86_64-windows`, `share/hitode/licenses/LunaHook64`
and the `#arch=win64` prefix template in
`share/hitode/prefix`. Its modules lose their COFF tables through the same
[compact.py](../tools/wine/compact.py) step as the bundled i386 half. DIST keeps
them. The same files give the same archive. The command prints the archive's size
and SHA-256.

The archive is an ordinary tar file in several xz streams. The first stream
holds the folders and `share/hitode/wine-x64.json`, which lists every file with
its size and SHA-256 and every other stream with its range, SHA-256 and files.
Each other stream is a block of whole files that decodes on its own. The packer
pins the modules that [layout.rs](../apps/adv-launcher/src-tauri/build/layout.rs)
names for the i386 half with `LunaHook64.dll` in place of `LunaHook32.dll`,
their static dependencies and everything that is not a
Windows module. Pinned files and deferred ones never share a block.

The launcher keeps the archive beside the files. Installation checks each
block's digest, unpacks the pinned files and leaves the other modules sparse,
as for the bundled half. The first open of such a module, by a program or by
the host through the combined installation's links, unpacks it and its
dependencies. The layer has a limit of its own: beyond its pinned files it keeps
128 MiB of the others, and reclaims them toward 112 MiB.

To publish it, upload the archive to a release and set the launcher's
[pinned URL and SHA-256](configuration.md#environment-variables). The template
links modules of both widths, so pack a build whose i386 half has the modules of
the [pinned distribution](../tools/release/wine.json).

## Text reader DLL

The player bundles `LunaHook32.dll` with i386 Wine. Only the downloaded Win64
layer carries `LunaHook64.dll`. Both use [the same adapter](../tools/text_reader/CMakeLists.txt)
and [pinned LunaTranslator revision](https://github.com/HIllya51/LunaTranslator/tree/1cafa7beee2548a8ad82ff26151bab092378fc88).
Use an MSVC developer prompt with Ninja and CMake 3.20+. Set `ADV_WINE_DIST`
to an independent copy of the distribution for that width.

For the Win64 layer, use an x64 prompt and a unified distribution. The build
checks the archive's SHA-256, compiles from it and installs it alongside the
GPLv3 license, attribution and adapter sources in `share/hitode/licenses/LunaHook64/`.

```bat
curl.exe -fL https://codeload.github.com/HIllya51/LunaTranslator/tar.gz/1cafa7beee2548a8ad82ff26151bab092378fc88 --create-dirs -o target/scratch/LunaTranslator.tar.gz
cmake -S tools/text_reader -B target/scratch/text_reader64 -G Ninja -DCMAKE_BUILD_TYPE=Release -DLUNATRANSLATOR_ARCHIVE=target/scratch/LunaTranslator.tar.gz
cmake --build target/scratch/text_reader64
cmake --install target/scratch/text_reader64 --prefix "%ADV_WINE_DIST%"
```

For the bundled reader, use an x86 prompt and the stripped i386 distribution.
Set `LUNATRANSLATOR` to the pinned checkout.

```bat
python tools/fixtures/check_hcode.py "%LUNATRANSLATOR%"
cmake -S tools/text_reader -B target/scratch/text_reader -G Ninja -DCMAKE_BUILD_TYPE=Release "-DLUNAHOOK_ROOT=%LUNATRANSLATOR%/src/NativeImpl/LunaHook"
cmake --build target/scratch/text_reader
cmake --install target/scratch/text_reader --prefix "%ADV_WINE_DIST%"
```

Keep the bundled reader's license, attribution and adapter sources in
`share/hitode/licenses/LunaHook/`. Publish the i386 distribution with its
LunaTranslator source archive and update [the Wine pin](../tools/release/wine.json).

On the test host, point `ADV_WINE_DIST` at the installation and run
`cargo test -p adv-shell --lib subtitles`. For upstream updates, check the
character tables, license, `upstream_revision`, archive digest and modification notice.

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
   checkout. Use [the S3 settings](configuration.md#saves-and-sync)
   on the clients.

For a new repository, run the [Python 3 helper](../tools/nas/export_bundle.py)
once on the host in a private terminal. It reads the same secret file
(or use `--secret-file`) and generates a random repository passphrase.
For an existing repository, add `--passphrase` to enter its passphrase privately.

```sh
python3 tools/nas/export_bundle.py --endpoint https://nas.local:7443
```

Import the same link on each device in **Saves & sync**. The link contains
both secrets in plaintext. Keep a private backup, avoid logs and online QR
tools, and use a local pipe to `qrencode -t UTF8` for a terminal QR code.

The player account can list the bucket and read and write objects. It cannot
delete objects or change bucket policy. Protect the account like a write key.
Back up the entire `saves` volume while the service is stopped. Keep the
secrets separately. `docker compose down -v` removes the volume.

For a disposable gateway test, use a certificate covering `127.0.0.1` and
listen on loopback port 7443. On Windows, pipe the test secret on the first
line followed by the test CA in PEM to
`cargo test --locked -p adv-launcher --lib nas_conditional_writes_and_encrypted_relay -- --ignored --nocapture`.

## Local output

Keep builds and [run output](investigation.md#local-output) under `target/`.
Before distribution, scan packages and licenses with
`python3 tools/privacy/scan.py --artifacts APP APK IPA LICENSES.zip`.
Mount DMGs and include their mounted directories in the scan.
