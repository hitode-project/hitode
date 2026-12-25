# Configuration

This page lists every environment variable, `adv-run` option and behavior-selecting Cargo feature, with its default. A change that adds or removes one updates this page in the same commit. Path values and captured output stay local.

Kinds:

- **Feature** changes what the program can do. New features are on by default or not merged; turning one on needs benefit data and no growth in the known-failure list.
- **Comparison** selects an old or new implementation during a migration. Each names the point at which it is removed.
- **Diagnostic** only observes or checks.
- **Fixture** controls self-written tests and the conditions they run under.

## Android display probe

The `debug.adv.probe.rotation` Android system property is diagnostic. Its default
is 0; 90, 180 and 270 select the base layer's SurfaceControl rotation. The
NativeActivity probe reads it on window creation. See
[the Android tools](../tools/android/README.md#surfacecontrol-display-probe) for
the build command and timing output.

## Launcher upscaling

The global filter offers Off, Anime4K, CuNNy, ArtCNN and k7_modernAnime; Off is the default.
This user-selected image treatment is an approved exception to the default-on feature rule.
Each game inherits the global choice unless it has an override, including an explicit Off choice.
Global preferences use `adv-launcher.prefs`; overrides use `adv-launcher.upscaling` in webview local storage.
The game overlay changes the override immediately. Filtering applies only when the physical viewport enlarges the game canvas.
Video at 720p or above bypasses super-resolution. This includes canvas-sized video a guest DirectShow renderer presents through Direct3D 9 during `Receive`. Redraws on that device keep the same treatment until the stream ends.
The models are Anime4K Upscale Denoise L, CuNNy2 4x12 NVL, neutral ArtCNN C4F16 and k7_modernAnime FHD x2.
Each runs once at 2x; linear resampling fits the result to the viewport.
With upscaling off, native GPU presentation uses sharp-bilinear sampling: integer enlargement retains hard pixels, while fractional enlargement blends pixel boundaries.

## Launcher runtime and library settings

`adv-launcher.prefs` stores interface language (`auto`, Chinese, Japanese or English), playtime tracking (on), background pause (on), Ctrl behavior (hold), FPS display (off), volume (70%) and mute (off).
Choose a style in Settings > Appearance. Desktop and phone use the same appearance preferences. Float is the default style and uses the selected accent for its background (solid, tonal, blended by default, or contrasting). Classic uses neutral surfaces. Upgrading from a version before Float became the default switches the style to Float once. The launcher remembers any subsequent selection. All styles follow the system light or dark mode unless overridden. The accent defaults to blue and can also be sky, teal, green, amber, pink, violet or graphite.

The library opens without a selected game unless a link or return action targets one. Click empty grid space, press Escape or close the detail panel to clear the selection. Filtering out the selected game clears it as well. The compact player does not select a card. With no selection, an arrow key starts navigation at the first visible card.

The Recently played category shows games last played less than seven days ago. The sort of the same name orders the current category without filtering it.

Float opens the desktop library with the most recently played game in a compact player. Sorting and filtering do not change that choice. With no sessions, the player stays hidden. Click the player or a card to open details. Use the chevron, click empty grid space or press Escape to collapse details into the player. Click empty space again or press Escape to dismiss the player for this visit. The grid and toolbar move together unless reduced motion is enabled. A narrow window uses a sheet. On phones, the first row holds search, sorting, statistics, import and settings. Tapping search expands the field across the toolbar. The four category filters stay available below in the same frosted style as the desktop sidebar. The highlight slides between filters horizontally on phones and vertically in the sidebar unless reduced motion is enabled. When space is tight, the categories switch to icons only. The game detail keeps the launch button, favorite, settings and more actions in one row at every width. Covers fade under the navigation as the library scrolls. The compact player at the bottom identifies the last available game by cover and title. Tap the summary for details or the play button to resume. Scrolling the library dismisses the compact player at every window size.

Immersive shows a featured game and a strip of covers. On large windows the cover takes the height of the screen and lights the ground around it. Wide art fills the top right corner and melts into that light instead of ending at an edge. The introduction of the game stands above the actions when one is known. Swipe horizontally or use Left and Right to switch games. Open All games to search, filter or arrange the library. Escape returns to the featured game. The background takes its colors from the visible cover and its light or dark ground from the current mode, with Solid, Glow, Sunbeams (default) and Type variants saved separately from Float's background. The Play button takes the color of the cover that differs most from the background, if there is one. With Sunbeams the color deepens along the beams towards the cover; Glow and Type instead guide framed cards with soft light sampled from the cover.

In either style, use Ctrl/Command+F or / to focus search. Enter selects the first result. Down moves keyboard focus into the results. Returning from save management restores the selected game.

Collage uses the accent to choose an illustrated day or night scene. The palette previews all eight scenes in the current light or dark mode. Stickers and the player thumbnail follow each cover's aspect ratio. On phones the player shows the name of the selected game. Click the same sticker again, click empty space or press Escape to clear selection. Scrolling hides the player until scrolling stops. Clearing the selection keeps it hidden. Drag a sticker with the mouse or hold and drag on touch to change the order, including when stickers are tilted. Align stickers straightens each row without changing the order. Holding a sticker near the bottom scrolls only to the last row and its player clearance. The illustration covers that entire area during a drag.

The palette reveals the new illustration from the selected swatch. During a window resize the illustration stays visible and the stickers scale together, then move into their new rows when the drag stops. Reduced motion skips the transitions, including the Immersive drawer, moving backgrounds and Collage player.

Collage remembers its size separately from the grid. Use the cover size slider in Arrange or on the wide toolbar (65–155%). With pinch zoom enabled, use two fingers or Ctrl/Command plus the mouse wheel. The slider and pinch gestures preview the size continuously and save it when the gesture ends. Ctrl/Command with plus or minus also changes the size and Ctrl/Command with zero resets it.

Float uses a two-column layout for settings and play statistics on wide windows. The statistics summary highlights the most-played game in the chosen period. The game menu keeps shortcuts together, beside the settings on short desktop windows and near the top of the phone drawer. The in-game controller and radial editors share their controls with the Settings pages. In the browser development server, starting an available game opens a simulated scene for testing the pause menu. No executable runs. Open `?game` to enter the first sample directly. Combine it with `?phone&game` for touch controls. Append `&cutout` for a notch or `&cutout=hole` for a camera hole. The cutout follows the top edge in portrait and the right edge in landscape. Single-game imports preview the selected VNDB thumbnail at its original aspect ratio. In the browser preview, VNDB candidates come from the in-memory sample library without a network search.

The style registry in `skins.ts` pairs each skin with a shared layout and grid gap. Use `data-layout` for common layout rules and `data-skin` for palette or shape overrides. The light or dark mode and accent remain independent. Visible covers supply local hues for details and shadows when the webview allows pixel access. Hidden, missing or unreadable artwork uses the accent hue.

Library covers with a width-to-height ratio of at least 1.3 span two columns when possible. Cards crop from the center and the detail view shows the full image.

Card text (title and brand where available) is centered by default. All styles and layouts share the same choice of left-aligned, centered or hidden text. Players who previously hid titles keep that choice. Hiding text preserves accessible names, search and detail titles. Unavailable games are dimmed by default. Turning off dimming leaves status badges, recovery actions and launch restrictions in place.
Settings > Advanced settings stores global overrides in `adv-launcher.prefs`: `system` holds the Windows environment and MIDI SoundFont, `tuning` the rest. A game's settings open the same page for that game; its `tuning` and `system` in `adv-launcher.game-settings` keep only what differs from the global choices. Changes apply at the next game launch.
The Windows environment covers region and interface language, time zone, Windows version, the date and environment variables. By default the region follows the game's encoding, the time zone follows the region, and games see Windows 10 and today's date. A date offset counts whole days, from 16800 back, which stays after 1980, to 36500 ahead; the page shows the date in the game's own time zone. Variables reach only the game's programs and do not configure Hitode or Wine. A game's variables join the global ones and win when names match; a value may name another variable as `%NAME%`. An imported SF2 or SF3 SoundFont replaces the bundled MIDI bank, which still plays when the file cannot be loaded.
Reset restores JIT with fast compilation, tiering, region linking, asynchronous compilation and the code cache. Row batching and automatic worker selection are on by default. Workers range from 0 (inline) to 64. Time skipping and audio are on, Shader Model 3 is off, and codecs use native acceleration.

Settings > Debugging & diagnostics shows the latest local crash report for each game. Highlight GPU redraw regions marks the areas updated each frame. On macOS and Android, enabling the local debugger allows inspection and control from the next game launch until the launcher exits. Android accepts adb shell or root peers. Both debug switches apply at the next game launch and reset on launcher exit.

Per-game settings in `adv-launcher.game-settings` override proportional scaling with integer, stretch or mobile custom aspect/zoom modes (`customAspect`, `customZoom`) and Ctrl hold with toggle mode. On mobile, selecting custom scaling also offers an interactive full-screen frame ratio editor from the pause drawer.
Launch arguments are stored there for each executable. The launcher passes the text as typed when it starts that executable as the game's main program. An empty field keeps the default command line.
The launcher offers Japanese (932), Simplified Chinese (936) and Traditional Chinese (950 / Big5) for game text when importing games and in per-game settings.
Font replacements, smoothing and up to four ISO images on D: through G: apply on the next launch; font and disc defaults follow the game and mount nothing.
The per-game Chinese font menu overrides common simplified and traditional Chinese families, including SimSun, SimHei, Microsoft YaHei and MingLiU.
The three font menus offer imported, shipped and host families; Auto restores the runtime's default matching.
A choice leaves out the families its target's file holds itself, wherever that file is installed, so a collection such as MS Gothic keeps each face; choices never chain.
A game's settings also list the families its last run asked for that no installed face or catalog replacement provided, each with its own replacement menu; those choices win over the three menus. Windows bitmap families such as System never appear there, and the list stays on the device, out of reports.
Importing a font file only installs it for the game; desktop launchers keep a copy among the imported files, as mobile ones do. An imported file that went missing offers no families until it is found again.
Imported font files are installed for the game's processes; a missing file is skipped with a diagnostic warning.
Every session also installs the font files in the game's directory and its subdirectories named with "font", and those installed in the prefix.
Font files dropped into drive C:'s `windows\Fonts` folder need no registry entry and serve every game; the Wine environment page counts and opens that folder, and the font menus offer its families with the host's.
A game's settings list its imported and shipped files.
Volume, mute, scaling and FPS controls in the game overlay apply immediately.
Snapshots include the independent game data directory and registry. Automatic backups default to on with five retained copies; retention choices are three, five or ten and exclude manual backups.
Cross-device save sync stores device identity, paired LAN peers, cloud settings and credentials under `<app_data_dir>/saves-sync/` (excluded from Android Auto Backup). LAN sync defaults to on (`lan.json`) and listens only while paired peers exist or pairing is active. Devices find each other's saves by the linked work: its VNDB, Bangumi or NextMoe ID, or the executable's fingerprint when no work is linked. A game takes the ID another device already uses, and devices in sync by fingerprint stay so after one of them links a work. The save page shows the key and accepts a manual one. Cloud sync supports WebDAV and S3-compatible stores (`cloud.json`, `cloud-secrets.json`) with HTTPS required by default, automatic launch and exit sync on by default, and end-to-end encryption on by default (Argon2id key wrapping, opaque blob paths and XChaCha20-Poly1305 with path-scoped AAD).

Automatic update checks default to on (`autoCheckUpdates`). The launcher checks the latest GitHub release in the foreground library at most once every 24 hours. Settings shows the installed version and offers manual checks even when automatic checks are off. A newer release is offered as a download link, and on macOS from a writable `.app` bundle it can also download, verify its hybrid Ed25519 + ML-DSA-87 signature, replace the bundle and relaunch in place.

On iOS, JIT warnings are shown by default; "Don't remind me again" on the library banner persistently hides both the banner and game-launch warnings (`hideJitWarnings`).
Settings > Storage on iOS has a switch that copies game folders into the app on import (`copyImports`, off by default because a copy takes space); it serves signatures that the system gives no access to picked folders. Copies appear under Manage game storage. The import offers the switch when the signature names another bundle identifier, when access is denied and once when the picker returns nothing; `folderAccessHintSeen` records that a folder was read in place or that the last offer was shown.
LiveContainer folder-import guidance is shown once and records `liveContainerImportHintSeen` when displayed.
On mobile, `hideControls` hides persistent in-game touch controls and the pull handle while playing (default off, leaving the pause menu reachable via system back on Android or left/right screen-edge swipes on iOS); its first display records `hideControlsHintSeen`.
Reusable mobile custom key layouts (opacity, auto-dim, per-key scale, hold/toggle mode and 4-way/8-way D-pads) and per-game layout selections use `adv-launcher.key-layouts` (default off, using the standard touch controls); an active custom layout hides the default sidebars and pull handle.
Both JIT and mobile guidance choices use `adv-launcher.prefs` and survive launcher restarts.

The import page lists VNDB candidates for the game and links only the one the user picks; the default is no link. Searching accepts names, `v` identifiers and VNDB visual novel links, ten candidates per page. Buttons below the list search NextMoe or Bangumi instead.

A work is identified by its VNDB ID. NextMoe and Bangumi add introductions and names, mostly in Chinese, and stand in for games VNDB does not list: such a game keeps the ID of the entry the user picked. When that entry, or one that shares an ID with it, later names a VNDB entry, refreshing the metadata adds it and keeps the title and cover. Linking an entry of either source also links the VNDB entry it names. Metadata in the game menu shows the sources of a game and adds, removes or replaces them. Entries are added by the IDs the sources share. Without one, Bangumi is searched by title, and only an exact title with the same year or developer is accepted. The introduction shown follows the launcher language: Chinese and Japanese prefer NextMoe, then Bangumi, then VNDB, and English prefers VNDB. A text in a language of the reader always comes before another language, and one written by people before a machine translation. Settings → Fetch metadata automatically lists the sources by priority: raising one prefers its introductions among those in the same language, and asks it earlier when VNDB finds nothing. VNDB is always searched first at import and stays the key of a work. Its cover is the default; when VNDB has none, the cover of another allowed source is used. Changing a cover offers those of every linked source beside the VNDB releases.

A one-time guide in the library, or on the first import, offers all sources preselected and sends nothing until the user agrees; dismissing it changes no source. Agreeing to NextMoe also fetches introductions for the games already linked to VNDB. Settings has a switch for each source. With NextMoe or Bangumi on, linking a work sends its ID or title there, and an import sends the game name when VNDB finds nothing. Settings → Cover lookup can fetch NextMoe introductions for all games linked to VNDB and sends only their VNDB IDs. Bangumi does not show restricted entries without an account, so they are missing from its results. NextMoe limits anonymous requests per address and day.
With VNDB on, an import searches it by game name. The choices live in `adv-launcher.prefs`. Files, paths and play history are never sent.
Search and import previews use VNDB thumbnails. Settings → Cover lookup sets the cover quality for imports, links, cover selections and refreshes. High (default) keeps the original. Medium downloads the original and saves a JPEG at quality 85, fitting the longer edge within 1280 pixels without upscaling. Low requests the thumbnail directly. Original downloads are limited to 2 MiB and 16 megapixels. If downloading, processing or caching the original fails, the launcher tries the thumbnail.
The launcher stores the image in `covers/` and its filename with the metadata in `library.json`. Refreshing preserves the independently editable display name. Existing covers stay in place until refreshed.
Unlinking leaves the display name and game data intact and disables automatic reassociation for that entry.

After selecting a VNDB work during import, use Choose cover. For an existing game use Change cover in its menu, even without a VNDB link. For a game linked only to another source it offers that source's cover and local images. The picker switches between Cover and Immersive art slots and aggregates release covers, NextMoe banners/covers/CGs, VNDB screenshots/CGs, in-game PNG screenshots from `screenshots/<game_id>/`, and local uploads. Drag inside the frame to move it, drag an edge or corner to resize it, or use the zoom slider or a two-finger pinch. Free mode allows independent changes to width and height. Import keeps a thumbnail draft until confirmation. Changing the selected work drops the draft. Saving requests only the selected cover and applies the same relative crop to the downloaded image. Local JPEG, PNG and WebP files up to 24 MiB are processed on the device. The saved image is limited to 2 MiB.

When NextMoe is enabled, linking, enriching, refreshing or filling entries also caches a high-resolution widescreen cover `banner` in `covers/` as the default Immersive art — only when the game's default cover is not already horizontal (`> 1.2:1`), the banner originates from real cover art (never an in-game screenshot fallback), and its dimensions are at least `800×450`. When the work references a Steam AppID and lacks a sharp `1280×720+` non-ultranarrow cover banner from NextMoe, Hitode upgrades to Steam's official CDN `page_bg_raw.jpg` (`1438×810` textless 16:9 key art) and also surfaces Steam's official CDN Hero (`library_hero_2x.jpg` / `library_hero.jpg`) and portrait covers in Change cover. Low-resolution scraped artworks (screenshots below `800×450`, covers below `600×400`) are filtered out automatically, and VNDB/NextMoe screenshots are only offered for manual selection in Change cover, never chosen automatically. Immersive mode and its launch backdrop prefer the game's custom Immersive art, then its cached banner, then its main cover; grids, Collage stickers and the Immersive strip keep the main cover. Original covers, banners, custom covers, custom Immersive art and their derived 2x upscaled JPEGs under `covers/upscaled/<filter>/` all live under `covers/` and share unified storage accounting, archival and orphan cleanup.

Settings → Cover lookup refreshes the filtered games by linked VNDB ID and shows their VNDB titles alongside any different display names. Batch updates skip custom covers unless Replace custom covers is selected. Search unlinked games sends those titles only on request and leaves each match for review. Choose a cover for a candidate before applying its metadata. Closing the picker returns to the selected candidate without discarding the search. Stop finishes the current request. Leaving the page stops the queue. Failed updates keep the previous art.

Settings → Cover lookup also offers Cover upscaling (`coverFilter` in `adv-launcher.prefs`, defaulting to follow the global upscaling filter, or selecting Off, `IllustrationJaNai V3` Denoise (`fdat-denoise`) / Detail (`fdat-detail`), Anime4K, CuNNy, ArtCNN or k7_modernAnime independently) and Auto upscale threshold (`coverUpscaleThreshold`, defaulting to strict `1080p`: short edge below 1080 and long edge below 1920, with `720p`, `1440p` and All options up to 2560 pixels on the longer edge). The `IllustrationJaNai V3` options run `FDAT_M` natively on `adv-gpu` (Metal and Vulkan) with zero external runtimes, automatically choosing native 4× when 2× would still fall below the target resolution (up to 1024 px on the input longer edge) and 2× otherwise, downloading only the 14.4 MiB compressed `.safetensors` entry on first use via HTTP Range with SHA-256 verification into `models/` (counted under Cache in Settings → Storage and removable via Clear cache). Each game can override cover upscaling in Change cover (`adv-launcher.cover-upscaling`: automatic, force upscale or keep original; forcing upscale when both global and cover filters are off uses CuNNy). Large cover views upscale qualifying local covers on demand once at 2x on a background GPU worker that pauses while a game runs and releases its device when idle; original covers in `covers/` stay unchanged and derived JPEGs are cached under `covers/upscaled/<filter>/` and pruned alongside unused covers.

Settings → Storage → Manage covers opens the same list. Cover files count separately from data and runtime files. Cleanup removes only unreferenced images and temporary files. Custom covers are stored separately from the VNDB link, survive unlinking and stay with archived play records. Reset cover restores the cached default or retrieves it from VNDB when needed. Browser preview changes last for the session.

## Environment variables

Header macros, placeholder names in script examples and names read only to clear old environments are not listed. Defaults come from the code that reads each variable.

| Name | Kind | Default |
|---|---|---|
| `ADV_A64_BASELINE` | Diagnostic | Off. Set to `1` to hold site plans at Tier-1 baseline and disable resident and worker overlays. |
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
| `ADV_HOST_FEATURES` | Diagnostic | Every detected feature; can only turn features off |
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
| `ADV_SAMPLES` | Fixture | Unset: tests that need games skip; `tools/smoke.py` reads its game list from `smoke.json` there |
| `ADV_SMOKE` | Fixture | The game list of `tools/smoke.py` (shape: `tools/smoke.example.json`); unset: `$ADV_SAMPLES/smoke.json` |
| `ADV_SHELL_LOG_TEST_CHILD` | Fixture | Unset; set by the parent test |
| `ADV_SOUND_BANK_CHILD` | Fixture | Unset; set by the parent test |
| `ADV_STATIC_CODEC_TEST_IMAGE` | Fixture | Unset: skip the local PE fixtures. Takes a path list with a Theora and SSE MDCT image first, and an optional x87 MDCT image second. |
| `ADV_TEST_FFMPEG` | Fixture | `ffmpeg` |
| `ADV_TEST_GPU_BACKEND` | Fixture | Automatic; `vulkan` or `metal` |
| `ADV_TEST_DISC` | Fixture | None; a read-only disc image must be given |
| `ADV_TEXT_DIAGNOSTICS` | Diagnostic | Off |
| `ADV_TIER1_CENSUS` | Diagnostic | Off; census of x87 exact-path forms |
| `ADV_VERIFY_FRAMES` | Diagnostic | Off; `1` executes full D3D9 and D3D11 frames and asynchronously compares pixels outside computed damage with the previous readback |
| `ADV_WINE_DIST` | Build / Fixture | The Wine installation bundled with the player; required for playable builds; `tools/macos/package_launcher.py` downloads the pinned build when unset. Unset: Wine integration tests skip and pass; set: it must be complete |
| `ADV_WINE_PROBES` | Fixture | Set by device runners to probes the host built; elsewhere tests build them |
| `HITODE_ANDROID_ASSET_DIR` | Build | Set by Gradle to the variant's generated assets directory. Unset outside Android packaging |
| `HITODE_ANDROID_ID_SUFFIX` | Build | Base ID `org.hitode.launcher`. Set by `package_launcher.py --side-by-side`. Debug builds append `.dev` |
| `VK_DRIVER_FILES` | Fixture | Unset: Vulkan loader discovers drivers. The lavapipe CI job selects its software ICD explicitly |

The `adv-dx/d3d9-counters` Cargo feature adds a D3D9 work report: retained
recording bytes and lookup operations per draw, changed entries per StateBlock
Apply, and eliminated dead frames/passes. It is diagnostic only. Builds without
the feature compile out the instrumentation. Lookup counts cover resource
identity resolutions and current/base content-version table probes in recording;
they exclude backend work and damage-history bookkeeping.

Build `adv-run` with `--features adv-shell/gpu,adv-shell/graphics-counters`
for the `graphics_parity` JSON report. Compare the same interval of a
title with and without `ADV_FORCE_D3D9=1`. The report counts guest GPU queue
submissions, bytes written into GPU-visible upload storage, and readback
payload bytes. Each front reports presents, published damage area in pixels,
and successful map or lock operations. `constant_time_maps` counts the
fixed-work paths that neither wait on GPU work nor copy or walk the resource.

`adv-device/test-support` is a fixture feature enabled by dev-dependencies. For
graphics it provides frame capture, submission pauses and simulated device loss;
for audio it provides `adv_device::sim`, a simulated output driven by a manual
host clock. Builds without it omit these hooks.

## adv-run options

`Options::parse_args` in `adv-shell` is authoritative; `adv-run --help` prints the same options. The library interface and the Android app configure themselves separately. Options that pick values of one capability share a row.

| Option | Kind | Default |
|---|---|---|
| `--exe` | Feature | Required; also accepted as a positional argument |
| `--wine` | Feature | Required: the Wine userland installation the game runs on |
| `--wine-prefix` | Host path override | One prefix shared by every game, beside the data folder |
| `--backend` | Diagnostic | `jit` (Tier 0 with the a64 translator); `interpreter` optional |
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
| `--help`, `-h` | Diagnostic | Help not shown |

The default-off features above conflict with the default-on rule; each must become default or be removed.

Wine sessions apply the shared engine and diagnostic settings, shader capabilities and cache location,
font files, family substitutions and smoothing, frame and time limits, and audio output selection.
`--report` includes whole-module Vorbis provider selection and callback/decoding counters.
It writes the final stop reason and full guest exit code even on a guest failure;
control snapshots retain `running` until execution stops. Ctrl acceleration uses the shared live key policy for
eligible delays and stays disabled once a child process has been created.
`--cdrom` accepts `.iso`, raw `.bin`/`.img`/`.mdf`, `.cue`, `.ccd`, `.mds` and `.nrg` images and reads
their first data track with the shared ISO9660/Joliet reader. Programs on drive C: keep their paths.
External game folders appear under `Games` on the first free drive from D: onward.
Writes under `Games` go to the original game folder. The drive root is read-only.
`--program` starts another program on the same drives instead of the EXE (WINE-SES-12): a DOS path
on a mounted disc, such as its setup, or a host file. Without an EXE it runs on its own, as a
disc's setup does; `--codepage auto` then reads the program, from its disc when it lies on one. `--install-dir` redirects `C:\Program Files` to the
selected host directory without replacing the prefix's own directory. Children inherit
both mappings; removing settings on the next run restores the prefix namespace.

## Cargo features

The execution engine is AArch64. Platform and device build capabilities such as `gpu` and `media` are described in [building.md](building.md).

`adv-gpu/backend` is enabled by default and provides GPU runtime access. Build scripts use `adv-gpu` with `default-features = false, features = ["precompile"]` for the naga host-shader compiler and binding descriptions without GPU backends or driver dependencies. Host compilation and runtime Metal lowering share their argument-index rules.

Host service CSV diagnostics also count successful guest bodies and ordinary fallbacks per API, with the guest fraction. Guest probes are installed only while host profiling, frame timing or frame-budget diagnostics are active; disabled bodies and fallback jumps contain no counter instructions.

### AArch64 compact window

`ADV_A64_COMPACT_WINDOW=1` runs the iOS guest window layout on other hosts: guests get 2 GiB, the always-accessible alias sits in the window's upper half, and all processes of a family share one window, mapping their memory into it in turn. iOS always uses it. It is read once, before the first window is created.

### AArch64 prepared code pool

`ADV_A64_CODE_POOL_MIB` sets the fixed host-process code pool in MiB (default 512; 128 on iOS, where the JIT debugger prepares every page). It is read once before the first translated guest runs; each process leases 64 MiB. On iOS, a short pool first halves the lease down to 16 MiB; full exhaustion or an invalid/unavailable pool falls back to Tier 0 with a capability warning; other hosts map overflow caches separately. Hosts may call `adv_cpu_a64::prepare_code_pool()` before creating machines to prepare executable memory explicitly.

Tier 0 baseline reports include `tier0_instructions` and `tier0_instructions_per_second` when `--profile`, `--frame-budget`, or the live debugger enables exact retirement counting. Otherwise these fields are null. Rates use total host wall time, including waits, and do not treat REP elements as separately retired instructions. The standalone `adv-cpu-core` example `tier0_baseline` prints synthetic-case JSON lines; `--seconds N` sets each case duration and `--iterations N` sets loop work per run.
