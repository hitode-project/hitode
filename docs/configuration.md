# Configuration

- Launcher settings for [runtime and library](#launcher-runtime-and-library-settings),
  [picture effects](#launcher-upscaling), [subtitles](#launcher-subtitles)
  and [local credentials](#local-credentials).
- [Environment variables](#environment-variables), [adv-run options](#adv-run-options)
  and [Cargo features](#cargo-features). See [building](building.md) for commands.

## Kinds of switches

Follow the [merge rules](../CONTRIBUTING.md#switches). Keep paths and captured output local.

- **Feature** changes what the program can do.
- **Comparison** selects an implementation during migration. State when to remove it.
- **Diagnostic** observes or checks behavior.
- **Fixture** controls a test or its environment.

## Launcher runtime and library settings

`adv-launcher.prefs` holds global preferences. Advanced settings store only
per-game differences in `adv-launcher.game-settings`. Changes to `system`
and `tuning` apply at the next launch.

### Runtime

| Setting | Default | Choices and scope |
|---|---|---|
| Language | `auto` | Chinese, Japanese or English |
| Playtime tracking and background pause | Both on | Global |
| Audio | On, 70%, unmuted | Overlay volume and mute apply immediately |
| FPS | Hidden | Overlay changes apply immediately |
| Ctrl skip | Hold | Per-game toggle mode |
| Scaling | Proportional | Integer, stretch or mobile `customAspect` and `customZoom`. Overlay changes apply immediately. |
| Windows | Windows 10, region follows encoding, time zone follows region | Override version, region, interface language or time zone |
| Date | Today in the guest time zone | Offset −16,800 to +36,500 whole days |
| Environment | Global values | Guest programs only. Game values win by name and may reference `%NAME%`. |
| MIDI | Bundled bank | Import SF2 or SF3. An unreadable file falls back to the bundled bank. |
| CPU | Fast JIT, tiering, region linking, async compilation and code cache on | Disabling tiering keeps the game and children at Tier 1 |
| Row batching | On, automatic workers | 0 runs inline, maximum 64 |
| Other tuning | Time skipping on, native codecs, Shader Model 3 off | Per-game overrides |
| Launch arguments | Empty | Passed as typed to the selected main executable |
| Encoding | Detected | Japanese (932), Simplified Chinese (936), Traditional Chinese (950 / Big5) |
| Discs | None | Up to four ISO images on D: through G: at next launch |

Font matching defaults to Auto. Set smoothing, language replacements or
individual missing-family replacements per game for the next launch.
An individual replacement takes priority. Imported fonts belong to the game.
The runtime also loads game fonts and shared fonts in the prefix's `windows\Fonts`.

### Library and devices

| Setting | Default | Choices and scope |
|---|---|---|
| Appearance | Float, blended background, system theme, blue accent | Classic, Immersive (Sunbeams) or Collage. Theme and accent are independent. |
| Covers | Pinch to resize on | Grid and Collage retain separate sizes (65–155%). |
| Cards | Centered text, unavailable games dimmed | Left-align or hide text. Dimming does not affect launch restrictions. |
| Cover badges (`coverBadges`) | All corners empty | Each corner of a Grid or Collage cover can show storage (local or [external](spec/host.md#host-lib-14-external-storage)), last played, playtime or favorite. A badge has one place. |
| Recently played | Less than seven days ago | The sort keeps the current category. |
| Updates | `autoCheckUpdates` on | Check GitHub in the foreground library at most once per 24 hours. Manual checks remain available. |
| Diagnostics | Off | GPU redraw highlighting and the local debugger take effect next launch and reset on launcher exit. The debugger allows inspection and control on macOS and Android. |
| iOS | `hideJitWarnings` and `copyImports` off | Show JIT reminders and read folders in place. `folderAccessHintSeen` and `liveContainerImportHintSeen` track import guidance. |
| Mobile | `hideControls` off, standard controls | `hideControlsHintSeen` tracks guidance. Custom layouts in `adv-launcher.key-layouts` replace sidebars and the handle. Android Back and iOS edge swipes still open pause. |

### Saves and sync

Snapshots include game data and registry. Automatic backups are on and retain
five copies (choices 3, 5 or 10). Manual backups are separate.

Sync uses a linked VNDB, Bangumi or NextMoe ID, an executable fingerprint
or a manual work key. Existing fingerprint pairs keep working after linking.
`<app_data_dir>/saves-sync/` stays out of Android Auto Backup.

| Setting | Default and scope |
|---|---|
| LAN (`lan.json`) | On. Listens only during pairing or while paired peers exist. |
| Cloud (`cloud.json`, `cloud-secrets.json`) | WebDAV or S3-compatible storage. HTTPS, sync at launch and exit, and end-to-end encryption default on. See [credentials](#local-credentials). |
| Sync and combine playtime | On for matching keys over paired LAN or encrypted cloud sync. Per-game exclusions persist. Disabling tracking pauses sharing. Turning off sync hides remote totals and leaves existing copies on peers. |

### Metadata and covers

Catalogs are preselected during setup. Nothing is sent until consent.
VNDB searches by game name. Enabled NextMoe and Bangumi lookups receive
a work ID or title. Files, paths and play history stay local. Linking
requires a selection. Unlinking preserves game data and the display name.

| Cover setting | Default | Alternatives |
|---|---|---|
| Quality | High, original up to 2 MiB and 16 MP, thumbnail on failure | Medium saves JPEG at quality 85 up to 1280 px. Low requests the thumbnail. |
| `coverFilter` | Follow the [global upscaling filter](#launcher-upscaling) | Off, a game filter or IllustrationJaNai V3 Denoise (`fdat-denoise`) or Detail (`fdat-detail`) |
| `coverUpscaleThreshold` | 1080p, short edge below 1080 **and** long edge below 1920 | 720p, 1440p or All up to a 2560 px long edge |
| `adv-launcher.cover-upscaling` | Automatic per game | Keep original or force upscale. Force uses CuNNy when both filters are off. |

Batch refresh skips custom art unless explicitly included. `library.json`
references originals in `covers/`. Smart cleanup removes unneeded files,
including derived images in `covers/upscaled/<filter>/`. Clear the launcher
cache separately to remove downloaded models in `models/`.

### Play accounts, records and reviews

Metadata lookup and account connections are independent. Review drafts stay
local until submission. Disconnect removes the local credential. Revoke the
token at the service to invalidate it.

| Service | Access and sharing |
|---|---|
| NextMoe | Browser OAuth. Public ratings require a recommendation. Opt in per game, work and account to upload this device's cumulative minutes at exit (tracking required, maximum 60,000). |
| Bangumi | Personal token with collection write access. Sync a status first. Collections default to private here. |
| VNDB | `listread` and `listwrite`. Votes, dates and potentially public list notes are separate. The list API cannot publish reviews. |

## Launcher upscaling

**Picture effects** in the pause menu overrides global settings immediately.
An explicit Off overrides an enabled global effect. Video at 720p or above
bypasses all three effects.

| Effect | Default | Choices | Per-game storage |
|---|---|---|---|
| Upscaling | Off, approved interactive exception | Anime4K, CuNNy, ArtCNN or k7_modernAnime. One 2× pass only when enlarging. | `adv-launcher.upscaling` |
| De-dithering | Off | Adaptive at original resolution | `adv-launcher.game-settings` |
| Display style | Original | Trinitron CRT, Retro CCFL LCD or Warm paper | `adv-launcher.game-settings` |

De-dithering and display style also work at native size or when shrinking.

## Launcher subtitles

Open **Subtitles & translation** in Settings or the pause menu.

| Setting | Default and scope |
|---|---|
| Subtitles | Off per game. Capture stays local until a translation action sends text. Hiding the bar keeps history capture and cancels pending automatic requests. |
| Auto-translate | Off. **Translate line** sends the current line, glossary and recent dialogue once. Automatic requests pause while Ctrl is held. Requests may incur charges. |
| Always auto-translate this game | Off. Authorizes future sessions on this device for the game and provider. Disabling subtitles or auto-translation clears permission. Switching providers or changing format, address, key or model normally requires reactivation. |
| Appearance | **Translation only** on. Global position, alignment, lock, width, font scale, background and colors. Moving the bar overrides position per game until **Follow global**. |
| History and cache | Up to 64 previous lines and 64 completed results per session. **Clear context** clears conversation and cache, keeping history and vocabulary. **Retranslate** bypasses cache. |

### Text sources

Automatic selection prefers a manual H-Code, then hooks detected by the
[guest DLL](building.md#text-reader-dll), then GDI. Without the DLL, manual
hooks and GDI remain available. Use **Text sources** for other languages
or ambiguous readings. Select from the last 128 sources in reading order,
speaker before dialogue. **Preview next line** sends no translation.
Saved sources must all match uniquely. Reselect missing sources or choose
**Automatic**.

- **Merge delay** waits 500 ms after the last fragment from each hook.
  Adjust it per game from 50 to 1,500 ms in 50 ms steps. Changes apply to
  new fragments. Buffers over 3,000 UTF-16 units flush immediately.
- **Repeated draws**, **inline ruby** and **control characters** default on.
  Each switch updates the preview independently. Turn all three off to see
  the original hook text in automatic or manual mode. Repetition patterns
  are learned per source for the current session only.
- GDI waits 500 ms. An unpunctuated GDI caption alone stays local for review.

Each game remembers source order, filters and H-Code. Codes are checked on attachment.
An H-Code cannot replace an engine probe at the same address. Supported x86
string types are `HS`, `HQ`, `HV` and `HU`. Character types are `HA`, `HB`,
`HW`, `HC` and `HI`. Prefix and type ignore case. Full-string `F` is uppercase.
Use a loaded image address, image offset or named direct export.

### Translation providers

Set a base URL, optional key and model. **Fetch models** sends no game text.
**Test connection** sends a sample sentence and may incur a charge.

| Format | Official base URL | Streaming endpoint | Key header |
|---|---|---|---|
| OpenAI Chat Completions | `https://api.openai.com/v1` | `/chat/completions` | `Authorization: Bearer` |
| Gemini GenerateContent | `https://generativelanguage.googleapis.com/v1beta` | `/models/{model}:streamGenerateContent?alt=sse` | `x-goog-api-key` |
| Claude Messages | `https://api.anthropic.com/v1` | `/messages` | `x-api-key` |

Full streaming endpoints also work. For Gemini, the URL and model field must agree. Use HTTPS or
loopback HTTP. **Allow LAN HTTP** permits a private IPv4 or unique local IPv6
address and sends keys and text unencrypted. Consent resets on import or
address change. URLs reject credentials, fragments and queries except
Gemini's `alt=sse`. Changing format or base URL clears the key.

Showing a key for 15 seconds, copying it to the system clipboard or exporting
keys requires device authentication. **Transfer providers** exports all
profiles and keys as password-encrypted text (1 MiB maximum). Send the password
separately. Import adds new profiles only. Verify endpoints before use.

| Advanced setting | Default | Choices |
|---|---|---|
| Target language | Blank follows the app | Any language the model understands |
| Reasoning effort | Low | Medium, high or provider default (omit). Explicit rejection retries without effort. Gemini 2.5 uses 128, 1,024 or 4,096 thinking tokens. |
| Max output tokens | Blank uses provider default, 4,096 for Claude | Positive integer. Some models include reasoning. |
| Context limit | 4 turns | 0–16 completed pairs, up to 4 KiB. Zero omits history and keeps local reuse. |
| System prompt | Blank restores built-in instructions | `{target}`, `{terms}` and `{names}`. Missing target instructions are prepended and missing tables appended. |

Authentication and billing errors pause automatic requests. Repairing a key or
model at the same address after such an error preserves prior authorization.
Gemini requests set four adjustable harm categories to `OFF`. Refusals and
truncated translations are never cached.

### Glossaries, dictionaries and cards

- Enter `original = translation` per line. Games inherit `adv-launcher.glossary`
  per target language unless disabled. Game entries in `adv-launcher.game-settings`
  win across both tables. JSON import adds missing originals to the `terms` and
  `names` draft. Catalog name import sends the linked work ID.
- Enable **Sync subtitles with saves** on both devices for the same work.
  Paired LAN or end-to-end encrypted cloud sync shares glossary changes,
  H-Code, source hints and cleanup preferences (1 MiB total). Newer glossary
  edits and deletions win. Preferences only fill gaps. Keys, dialogue, history,
  layout and activation stay local.
- Import Yomitan v3 `.zip` dictionaries into `<app_data_dir>/dictionaries/`
  for offline lookup. None are bundled. Kanji dictionaries are unsupported.
  Tap lookup defaults on after import and shows the original even in
  **Translation only** mode.
- macOS requires Anki with [AnkiConnect](https://ankiweb.net/shared/info/2055492159)
  on its default port without an API key. Android needs AnkiDroid permission.
  Cards default to the `Hitode` deck (`::` for subdecks) and include a
  screenshot except for history lines.

## Local credentials

Translation profiles (`<app_data_dir>/translation/settings.json`) and cloud
credentials use Keychain with XChaCha20-Poly1305 on Apple devices or Android
Keystore with AES-GCM. Android backups exclude both. If protection is
unavailable, Hitode can store credentials in private plaintext files
(`0600` on Unix) with a notice in Settings. Locked encrypted files are preserved. Unlock the device
or keychain to retry. Keep the cloud passphrase separately.

Play account tokens under `<app_data_dir>/play-accounts/` require device
protection. Otherwise connections last only for the session. Save sync
excludes credentials.

## Android display probe

`debug.adv.probe.rotation` selects 0 (default), 90, 180 or 270 degrees at
[probe window creation](../tools/android/README.md#surfacecontrol-display-probe).

## Anonymous report delivery

Reports use the configured HTTPS proxy, including `socks5h`. The Worker
requires a verified `DIGEST_TO` secret with no default. The 01:00 UTC digest
skips days without active reports.

## Environment variables

Header macros, placeholder names in script examples and names read only to clear old environments are not listed. Defaults come from the code that reads each variable.

| Name | Kind | Default |
|---|---|---|
| `ADV_A64_BASELINE` | Diagnostic | Off. Set to `1` to hold site plans at Tier-1 baseline and disable resident and worker overlays. |
| `ADV_A64_CODE_POOL_MIB` | Host override | 512 MiB; on iOS, adaptive up to 128 MiB on limited maps or the largest of 128, 256, 384 and 512 MiB on jumbo maps leaving 4 GiB VA free (from iOS 26 also at most a quarter of available memory with 512 MiB left). Overrides obey the same iOS limits. Read once before translation. Caches start at 8 MiB and grow up to 512 MiB; iOS halves short leases down to 4 MiB before falling back to Tier 0, while other hosts map overflow separately. |
| `ADV_A64_COMPACT_WINDOW` | Host override | Always on for iOS. Set `1` elsewhere before the first window for one shared family window with 2 GiB of guest space, or `tight` to also place the alias in the upper half. |
| `ADV_ANDROID_SHELL_BUILD` | Fixture | Build-time label `unrecorded` |
| `ADV_ARTIFACT_ROOT` | Fixture | The repository `target` |
| `ADV_AUDIO_CAPTURE_CALLBACK` | Diagnostic | No output |
| `ADV_AUDIO_DUMP_CHUNKS` | Diagnostic | Off; on when set |
| `ADV_AUDIO_DUMP_DIR` | Diagnostic | No output; needs `ADV_AUDIO_TRACE` |
| `ADV_AUDIO_MUTE_DEVICE` | Diagnostic | Off; `1` mutes the physical output |
| `ADV_AUDIO_TRACE` | Diagnostic | No output |
| `ADV_CODESIGN_IDENTITY` | Feature | Unset: `tools/macos/package.py` signs ad hoc |
| `ADV_CONTROLLED_FAULT_CASE` | Fixture | Unset; set by the parent test |
| `ADV_CPU_DIRECT_PROBE` | Fixture | Unset; set by the parent test |
| `ADV_DDRAW_LEGACY` | Diagnostic | Off. Set to `1` to force the DirectDraw-only path by refusing native Direct3D interfaces. Use for the DirectDraw 3D exposure comparison. |
| `ADV_DEBUG` | Diagnostic | Off; `1` serves the interactive debugger, as `adv-run --debug`; `damage on` / `damage off` toggles the GPU damage overlay |
| `ADV_DLL_DRIVER_RUNNER` | Fixture | Unset: skip the runner check |
| `ADV_ENGINE_BENCH_ENGINES` | Fixture | Both the interpreter and the platform engine |
| `ADV_ENGINE_BENCH_SCALE` | Fixture | `100` percent of the default iterations (1 to 1000) |
| `ADV_ENGINE_BENCH_WORKLOADS` | Fixture | All workloads |
| `ADV_FIXTURE_ENV_83F2` | Fixture | Set and cleared by the fixture |
| `ADV_FIXTURE_OTHER_83F2` | Fixture | Deliberately undefined variable read by the fixture |
| `ADV_FONT_DIR` | Feature | System font folders only |
| `ADV_FONT_PROFILE` | Fixture | No controlled font profile |
| `ADV_FORCE_D3D9` | Diagnostic | Off. Set to `1` to refuse D3D10 and D3D11 device creation so titles with a D3D9 fallback use it. |
| `ADV_VERIFY_SOFTWARE_FRAMES` | Diagnostic | Off; any value compares incremental software storage and conversion against full-frame references |
| `ADV_HOST_FEATURES` | Diagnostic | Every detected ARM64 feature; comma-separated `-name` tokens can only turn extensions off for the AArch64 translator (also disabling dependent extensions such as `flagm2`, `rpres` and `sve2`), and are included in the persistent translation-index cache key for both x86 and AMD64 targets. `tools/scenarios/run.py` exercises `native`, `armv8-baseline` and `armv8-compact` profiles (including `verify-amd64` for AMD64 JIT verification). |
| `ADV_HOST_FEATURES_REPORT` | Diagnostic | Off |
| `ADV_INTERP_TRACE_DIR` | Diagnostic | No output |
| `ADV_INTERP_TRACE_MAX` | Diagnostic | `4096`, at most 100000 |
| `ADV_INTERP_TRACE_OPERANDS` | Diagnostic | Off |
| `ADV_INTERP_TRACE_RANGES` | Diagnostic | No ranges; set with `ADV_INTERP_TRACE_DIR` |
| `ADV_INTERP_TRACE_START` | Diagnostic | No delay; when set, observation starts at that PC |
| `ADV_INTERP_TRACE_WATCH_DWORD` | Diagnostic | None; watches one DWORD at interpreter dispatch boundaries |
| `ADV_INTERP_TRACE_STACK_WORDS` | Diagnostic | `4` (0 to 8) |
| `ADV_IOS_JIT_AT_LAUNCH` | Fixture | Unset; `enable`, `ddiStatus` or `downloadDdi` runs that JIT helper task at launch |
| `ADV_JIT_MAP_DIR` | Diagnostic | No output |
| `ADV_JIT_VERIFY` | Diagnostic | Off; `1` or `strict` |
| `ADV_MMIO_TRACE` | Diagnostic | No output |
| `ADV_PERF_MAP_DIR` | Diagnostic | No output |
| `ADV_PERSONALITY_STRICT` | Comparison | Off: only implemented and reviewed exports are discoverable. Removed when the dynamic export policy comparison ends |
| `ADV_PRINTF_DIAG_PATH` | Diagnostic | No output |
| `ADV_PRINTF_DIAG_WORDS` | Diagnostic | Empty filter; needs `ADV_PRINTF_DIAG_PATH` |
| `ADV_PRIVACY_TERMS` | Diagnostic | The local `.privacy-terms`, if present |
| `ADV_RECORD_INPUT` | Diagnostic | No recording. Set a path to [record input](investigation.md#record-and-replay). |
| `ADV_SAMPLES` | Fixture | Unset: tests that need games skip; `tools/smoke.py` reads its game list from `smoke.json` there |
| `ADV_SMOKE` | Fixture | The game list of `tools/smoke.py` (shape: `tools/smoke.example.json`); unset: `$ADV_SAMPLES/smoke.json` |
| `ADV_SHELL_LOG_TEST_CHILD` | Fixture | Unset; set by the parent test |
| `ADV_SOUND_BANK_CHILD` | Fixture | Unset; set by the parent test |
| `ADV_STATIC_CODEC_TEST_IMAGE` | Fixture | Unset: skip the local PE fixtures. Takes a path list with a Theora and SSE MDCT image first, and an optional x87 MDCT image second. |
| `ADV_TEST_FFMPEG` | Fixture | `ffmpeg` |
| `ADV_TEST_GPU_BACKEND` | Fixture | Automatic. Select `vulkan` or `metal`. GPU tests fail if no device opens. |
| `ADV_TEST_DISC` | Fixture | None; a read-only disc image must be given |
| `ADV_TEXT_DIAGNOSTICS` | Diagnostic | Off |
| `ADV_TIER1_CENSUS` | Diagnostic | Off; census of x87 exact-path forms |
| `ADV_VERIFY_FRAMES` | Diagnostic | Off; `1` executes full D3D9 and D3D11 frames and asynchronously compares pixels outside computed damage with the previous readback |
| `ADV_WINE_DIST` | Build / Fixture | The Wine installation bundled with the player; required for playable builds; `tools/macos/package_launcher.py` downloads the pinned build when unset. PE32+ (AMD64) executables require a unified Win64+WoW64 distribution with both `lib/wine/x86_64-windows` and `lib/wine/i386-windows` modules. Wine tests fail when it is unset or incomplete |
| `ADV_WINE_BUNDLED_DIST` | Fixture | Unset. An i386-only installation, beside a unified one in `ADV_WINE_DIST`, for the `win64` test that adds and removes the 64-bit half between sessions |
| `ADV_WINE_PROBES` | Fixture | Set by device runners to probes the host built; elsewhere tests build them |
| `HITODE_ANDROID_ASSET_DIR` | Build | Set by Gradle to the variant's generated assets directory. Unset outside Android packaging |
| `HITODE_ANDROID_ID_SUFFIX` | Build | Base ID `org.hitode.launcher`. Set by `package_launcher.py --side-by-side`. Debug builds append `.dev` |
| `HITODE_COMPONENT_ARCHIVES` | Fixture | Unset. A folder with the published Wine Mono and Win64 layer archives for the ignored `published_archives_install` test |
| `HITODE_WINE_X64_SHA256` | Build | SHA-256 of the archive at `HITODE_WINE_X64_URL`; both are pinned in [`redist.rs`](../apps/adv-launcher/src-tauri/src/redist.rs) |
| `HITODE_WINE_X64_URL` | Build | The GitHub Releases URL the launcher downloads the [Win64 layer](building.md) from. Set it together with its SHA-256 |
| `VK_DRIVER_FILES` | Fixture | Unset: Vulkan loader discovers drivers. The lavapipe CI job selects its software ICD explicitly |

## adv-run options

See [`Options::parse_args`](../crates/adv-shell/src/lib.rs) or `adv-run --help`.
Launcher defaults are [separate](#runtime).

| Option | Kind | Default |
|---|---|---|
| `--exe` | Feature | Required unless `--program` is given. Also accepted positionally. |
| `--wine` | Feature | Required: the Wine userland installation the game runs on |
| `--wine-prefix` | Host path override | One prefix shared by every game, beside the data folder |
| `--mono-dir` | Host path override | The Wine Mono in the prefix, then in the distribution. Takes a Wine Mono package or a folder of `wine-mono-*` packages |
| `--backend` | Diagnostic | `jit` (Tier 0 with the a64 translator); `interpreter` optional |
| `--row-workers` | Feature | Automatic (up to 3). Accepts 0 (inline) to 64. |
| `--no-row-batching` | Diagnostic | Absent. Row batching enabled. |
| `--compile` | Feature | `fast` or optional `speed` |
| `--no-tiering` | Diagnostic | Absent. Set to stay at Tier 1 without optimized loops or worker jobs. |
| `--no-region-linking` | Diagnostic | Absent. Set to return to the dispatcher between regions. |
| `--sync-compilation` | Diagnostic | Absent. Set to compile on the execution thread. |
| `--no-code-cache` | Diagnostic | Absent. Set to disable `adv-shell`'s persistent translation-index metadata cache (one index per program and, for Win64, per DLL, keyed by the file's SHA-256, `HostFeatures`, host page size and compact-window mode; no raw A64 machine code is persisted under A64-ISA-2). |
| `--no-time-skip` | Diagnostic | Absent: startup clock polling and Ctrl time skip allowed when their conditions hold |
| `--codepage` | Feature | `auto`: 936 for marked or mostly GB2312 executables, otherwise 932; `932`, `936` and `950` (Big5) override |
| `--headless` | Fixture | Off: a host window is shown |
| `--codec-kernels` | Diagnostic | `native`; `guest` runs guest code and `verify` compares guest and native results. The report's `codec` section includes MDCT and Theora counters. |
| `--audio` | Feature | Off; headless runs simulate the device. To become default or be removed with the normal-play audio baseline |
| `--hidden` | Fixture | Off |
| `--gpu-software` | Diagnostic | Off: the adapter is chosen automatically |
| `--headless-gpu` | Fixture | Off; needs `--headless`, and a `gpu` build except on macOS |
| `--d3d9-sm3` | Feature | Off. To become default or be removed at capability acceptance |
| `--d3d9-shader-cache` | Host path override | Defaults to `--data-dir/artifacts/gpu`; stores bounded WGSL, portable pipeline recipes and supported native driver caches |
| `--width` | Feature | `640` |
| `--height` | Feature | `480` |
| `--frames` | Fixture | No frame limit |
| `--seconds` | Fixture | No wall-clock limit |
| `--data-dir` | Feature | `target/adv-data/<exe>` |
| `--cdrom` | Feature | None; repeat to mount read-only disc images |
| `--install-dir` | Feature | None: `C:\Program Files` lives in the data folder |
| `--program` | Feature | None: the EXE runs |
| `--arguments` | Feature | Empty; needs `--program` |
| `--report` | Diagnostic | No output |
| `--screenshot` | Diagnostic | No output |
| `--trace` | Diagnostic | No output |
| `--host-profile` | Diagnostic | No output |
| `--schedule-profile` | Diagnostic | No output |
| `--auto-dialog-ms` | Fixture | No automatic dialog choice |
| `--profile` | Diagnostic | Off |
| `--frame-budget` | Diagnostic | Off; headless with one guest worker only |
| `--control-stdin` | Diagnostic | Off |
| `--record-input` | Diagnostic | No recording; also `ADV_RECORD_INPUT=PATH` |
| `--text-log` | Diagnostic | No output; writes the session's text records (WINE-UNIX-8) as JSON lines, which hold game text and stay local |
| `--text-probes` | Diagnostic | No probes; adds hits of the probes a local file lists to `--text-log` (EXEC-PROBE-1), one `ID IMAGE RVA BYTES TIMING [SPAN [SPAN]]` per line |
| `--debug` | Diagnostic | Off. Serve the [live debugger](investigation.md#live-debugger). |
| `--help`, `-h` | Diagnostic | Help not shown |

### Drives and programs

- Guest C: paths stay unchanged. External game folders appear under `Games`
  on the first free drive from D: onward. **Writes under `Games` reach the
  original folder.** The drive root is read-only.
- `--cdrom D=PATH` reads the first data track of `.iso`, `.bin`, `.img`,
  `.mdf`, `.cue`, `.ccd`, `.mds` or `.nrg` images.
- `--program` accepts a host file or a DOS path on a mounted disc. With an
  EXE it uses the same drives. Without one, `--codepage auto` reads the program.
- `--install-dir` redirects `C:\Program Files` to a host directory in place. Its
  folder `Program Files (x86)` is the C: folder of that name.
  Children inherit the mappings. Omitting them next run restores the prefix.

## Cargo features

| Feature | Default and purpose |
|---|---|
| `adv-gpu/backend` | On. The player uses Metal on Apple platforms and SPIR-V on other targets. Display embeds only the target format. |
| `adv-gpu/precompile` | Build scripts disable default features and select this for host shader compilation without drivers. The compiler validates both outputs and hashes them together. |
| `adv-shell/gpu`, `adv-shell/media` | Off in the shell by default. [Runner builds](building.md#command-line-runner) can enable GPU and FFmpeg support. |
| `adv-dx/d3d9-counters` | Off. D3D9 recording, state changes and eliminated frames or passes. |
| `adv-shell/graphics-counters` | Off. Build `adv-run` with `--features adv-shell/gpu,adv-shell/graphics-counters` for the `graphics_parity` report. |
| `adv-device/test-support` | Enabled by dev-dependencies for graphics fixtures and simulated audio. |
