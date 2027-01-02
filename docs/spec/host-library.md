# Host library and network games

ID prefix: HOST-LIB
ID prefix: HOST-RUN
ID prefix: HOST-VNDB
ID prefix: HOST-UPDATE
ID prefix: HOST-NET

This spec covers the desktop game library, run controls, metadata, updates and network games. [host.md](host.md) covers the rest of the host shells, [host-saves.md](host-saves.md) covers persistence and saves, and [README.md](README.md) explains the format.

## Desktop game library

### HOST-LIB-1 Storage and removal
**Rule**: The version 1 library MUST use camelCase fields in `<app_data_dir>/library.json`, atomically replaced through `library.json.tmp`, and retain local-date `daily` totals permanently. Corrupt files MUST be renamed to `library.json.bad-<unix ms>` and logged, then startup MUST use an empty library. Removal MUST leave game files and saves intact, and old libraries lacking `daily` MUST backfill sessions once.
**Applies to**: Launcher, desktop and Android
**Verification**: Test

Removing a game with play history or saves archives it under `records`, keeping its `daily` totals and cached cover.

An empty folder means unlinked. Linking MUST validate the executable and preserve the game ID and history. Batch linking MUST apply the confirmed selection atomically.

### HOST-LIB-10 Library order
**Rule**: The order of `games` in `library.json` MUST be the launcher's custom order. `library_reorder` MUST accept only a list naming every game exactly once and MUST otherwise leave the order unchanged. Games added later MUST be appended.
**Applies to**: Launcher, desktop and Android
**Verification**: Test

### HOST-LIB-11 Registry file discovery
**Rule**: Folder inspection MUST list top-level `.bat`, `.cmd` and `.reg` files case-insensitively. Ordering MUST place registry-named scripts before registry `.reg` files and other entries.
**Applies to**: Launcher
**Verification**: Test

### HOST-LIB-2 Executable candidates
**Rule**: Top-level `.exe` candidates, all listed in scan results, MUST use case-insensitive extensions, decreasing size, automatic code pages and Machine mappings `0x14c=x86`, `0x8664=x64`, otherwise `other`. Suggestion MUST return the largest supported program or null, excluding `setup*`, `install*`, `unins*`, `config*`, `unitycrashhandler*` stems, NSIS and mostly-appended-payload packages, and console programs. Candidate and scan `inLibrary` MUST match canonical folder and case-insensitive exe, while inspection-level `inLibrary` MUST match any entry in the folder.
**Applies to**: Launcher, desktop and Android
**Verification**: Test

Windows native imports, scans, linking and launches MUST leave architecture support to the Windows loader. Other hosts MUST support x86 and x64 programs, whether or not the components these need are installed (HOST-LIB-17, HOST-LIB-18). They MUST suggest an x64 program only when no x86 one qualifies.

A scan MUST visit visible subdirectories up to the selected depth, even if an ancestor has executable candidates.

### HOST-LIB-16 Windows native sessions
**Rule**: Native launches MUST resolve a regular top-level executable in its registered folder. Only one session MAY own game tracking at once. Only an installed x86 main program MAY launch through Locale Emulator.
**Applies to**: Launcher, Windows
**Verification**: Test

Use ordinary Win32 paths for native commands, working directories and shortcut targets when the path fits below MAX_PATH and all components retain their meaning. Keep canonical paths for containment and process tracking. Desktop shortcuts MUST pass only --launch and a registered, installed game ID to Hitode. Profile discovery reads only the selected tool’s adjacent configuration and never starts it. An auxiliary program MUST retain the registered main program's save identity. A launch tracked by a Windows job MUST wait for game-folder descendants even when their intermediate launcher exits first. After a successful launch from Hitode, the visible manager minimizes until the tracked game processes have exited. Restore only the same, still-minimized window. External launches and failed starts leave the manager alone.

External tool paths stay on this PC. Automatic discovery MUST check only the Explorer context menu registration and validate `LEProc.exe` beside the registered handler. Removing the path MUST suppress discovery until manual selection. Without a shared path, the Windows encoding row offers that selection. Otherwise it shows the standard encoding choices plus non-preset profiles from `LEConfig.xml`. Game settings also expose per-game Locale Emulator overrides: automatic, off, a profile or a custom GUID. Hitode MAY append missing Japanese (932), Simplified Chinese (936) and Traditional Chinese (950) preset profiles to `LEConfig.xml` without modifying existing entries. An x86 main program MUST launch directly without a tool path, when turned off, or in auto mode when its code page matches `GetACP()`. Otherwise it MUST use an explicit valid profile GUID when set. Without one, it uses the matching preset profile, the first matching location or the tool default. Japanese locations map to 932, Simplified Chinese to 936 and Traditional Chinese to 950. An explicit profile, enable or per-program path forces Locale Emulator even on a matching system code page. Preset insertion MUST preserve existing GUIDs and their case, avoid collisions and leave invalid configurations unchanged. Automatic selection MUST recheck a missing executable against the registration unless discovery was dismissed. Explicit encoding and profile choices MUST clear stale per-program tool paths. LunaTranslator and Magpie run on request or after a main game starts, including detected external sessions. Each of these two tools has an independent automatic start switch, initially off, and a per-game override. Use only registered executables without arguments, skip tools already running in this player session and never count their lifetime as play time.

### HOST-LIB-15 Windows companion
**Rule**: External sessions MUST match a registered executable by canonical path, and exiting Hitode MUST leave native games running. Closing the manager with background service enabled MUST leave tracking and synchronizing available. Tray sync requests received during play MAY be combined and MUST run when the activity lease becomes available.
**Applies to**: Launcher, Windows
**Verification**: Test

The launcher MUST treat a running native session as active even while the library is visible. The tray MUST show read-only sync status and report manual sync results when notifications are enabled. Recent games MUST offer at most three played, installed games without adult flags, newest first, using shortcut launch checks. The Windows tray menu keeps a fixed **Saves & sync** entry. The tooltip can show both game activity and pending transfers without revealing a game title or file path. Toast text MUST also omit titles and paths. Activation opens the affected game’s Saves page, falling back to Saves & sync if the game is gone.

### HOST-LIB-3 Launch and play sessions
**Rule**: `start_game` MUST resolve the id's executable, code page and independent `<app_data_dir>/games/<id>` directory. Completion MUST update `lastPlayed` and persist nullable `lastRun` with end time, summary and any error. The library MUST be saved before emitting `game_finished`, whose exit and error payloads MUST include `gameId`.
**Applies to**: Launcher, macOS
**Verification**: Test

### HOST-LIB-9 Missing modules
**Rule**: A program that ends with `STATUS_DLL_NOT_FOUND` MUST fail its launch with the first module in its static import closure that is missing. The closure MUST follow modules beside the program, and the launcher MUST word the error for the player. When a known redistributable supplies that module, the launcher MUST offer one-step installation into `syswow64` without overwriting Wine CRT modules.
**Applies to**: Launcher, macOS
**Verification**: Test

A program whose image has a CLR header MUST fail before it starts with `missing_component:wine-mono` while its session would find no Wine Mono. Any other non-zero zero-frame exit caused by the unbundled `.NET` runtime MUST fail with `missing_dll:mscoree.dll`. Both offer Wine Mono (HOST-LIB-17). After an installation the launcher MUST start the program that failed, which need not be the game's main one.

### HOST-LIB-4 Stop game
**Rule**: `stop_game` MUST request normal session closure, and force closure only when the game screen's explicit 强制结束 passes `force`. With no running session it MUST return `no game is running`. Completion MUST use the existing finish callback and `game_finished` event without quitting the launcher.
**Applies to**: Launcher, macOS
**Verification**: Review — the command runs on the AppKit main thread and requires a native session.

### HOST-LIB-5 Drive C:
**Rule**: Games MUST write their own folders in place, and every 32-bit game MUST share one Wine prefix in the app data directory. The launcher MUST open the shared drive C:, which holds what games write elsewhere, in the system file manager. iOS MUST keep drive C: in the app's Documents, and Android MUST serve it through a documents provider.
**Applies to**: Launcher
**Verification**: Review — the file managers run on a device.

### HOST-LIB-6 Playtime tracking
**Rule**: With playtime tracking enabled, active play MUST accumulate `playSeconds`, retain 30-day sessions and split `daily` at local midnights across incremental checkpoints and completion. Disabled tracking MUST preserve existing statistics without adding sessions, duration or daily totals. Tracking preferences MUST persist across launcher restarts.
**Applies to**: Launcher
**Verification**: Test

Incremental checkpoints on pause, backgrounding, sleep and power-off MUST update one `sessions` entry per run without double-counting. Active play MUST count toward its own local date. Paused and sleeping intervals MUST NOT accrue duration.

### HOST-LIB-7 Managed game copies
**Rule**: Game storage MUST enumerate complete copies below `<app_data_dir>/imports`. Deleting a copy MUST retain library entries and separate save data. Export MUST retain its source.
**Applies to**: Launcher
**Verification**: Test

On iOS, startup MUST rebind missing managed paths after container changes by matching copy IDs and preserving relative locations. Installed-game executables MUST remain inside the same copy after rebinding. Pending setup entries MUST have an empty executable and rebind only at their copy root. Cleanup MUST protect a missing path only when its iOS container differs and its copy ID matches. Relinking MUST validate every affected executable.

### HOST-LIB-8 Cache clearing
**Rule**: Clearing the launcher cache MUST remove rebuildable graphics caches, obsolete runtimes and crash staging directories without following symbolic links. It MUST NOT modify game files, saves, covers, library records or installed components.
**Applies to**: Launcher
**Verification**: Test

### HOST-LIB-13 Cover storage
**Rule**: Cover cleanup MUST preserve originals referenced by games or archived records and MUST NOT follow symbolic links. Smart cleanup MUST retain upscales needed by any owner under its effective filter and resolution threshold. Single-game cleanup MUST keep shared upscales.
**Applies to**: Launcher
**Verification**: Test

### HOST-LIB-14 External storage
**Rule**: `library_list` MUST mark games on removable volumes and mounted network shares as external. It MUST also mark managed copies that a server backs. Other folders MUST count as local, and `library.json` MUST NOT hold the mark.
**Applies to**: Launcher
**Verification**: Test

A disconnected volume and a network game downloaded in full stay external. Android's built-in shared storage is local. iOS mounts the drives and SMB shares of the Files app below `Library/LiveFiles`. It gives no way to tell third-party file providers from local storage, so their folders count as local.

### HOST-LIB-12 Wine environment maintenance
**Rule**: Wine environment cleanup MUST measure and remove selected prefix areas without following symbolic links or double-counting temporary directories. Non-temporary resets while the Wine server has started MUST be deferred to the next launch before server startup.
**Applies to**: Launcher
**Verification**: Test

The backup of an upgraded win32 prefix (WINE-SES-3) counts as temporary: it goes only when the player cleans temporary files.

### HOST-LIB-17 Downloadable components
**Rule**: The launcher MUST NOT bundle Wine Mono. Only local builds with a unified `ADV_WINE_DIST` may bundle the Win64 half of Wine. The launcher MUST install either component on request by download or from a picked file.
**Applies to**: Launcher, macOS, iOS and Android
**Verification**: Test

The launcher MUST show progress and offer cancellation for each HTTPS download, use only the component's hosts and verify the pinned SHA-256 of downloaded archives. Unpacking MUST bound sizes and counts, reject links and outside paths, and replace the component only once complete.

| Component | Publisher | Folder in the app data directory |
| --- | --- | --- |
| `vc140-mfc` | Microsoft | None: its DLLs go into `syswow64` (HOST-LIB-9) |
| `wine-mono` | WineHQ | `components/mono` |
| `wine-x64` | Hitode's GitHub Releases | `components/wine-x64` |

Every component's download MUST show its progress and let the player stop it.

The Win64 component carries the optional LunaHook64 reader and its corresponding source and license. A picked archive is checked by its contents. Wine Mono MUST have its required files, and the Win64 half the Wine version, block digests and startup files that it lists. Its archive stays installed, and the modules that startup does not need stay deferred (HOST-SES-15). Runtime cleanup MUST NOT remove installed components. The player can install, replace or uninstall either whenever no session runs, without a restart.

### HOST-LIB-18 64-bit programs
**Rule**: 32-bit and 64-bit programs MUST run on the player's one prefix (WINE-SES-1), on both halves of Wine whenever the Win64 half is installed. Without it, a launch that needs it MUST fail with `missing_component:wine-x64`, for which the launcher offers installation and a retry. Installing, replacing or removing it MUST take effect at the next launch in the same process, and MUST keep the prefix.
**Applies to**: Launcher, macOS, iOS and Android
**Verification**: Test

When neither source provides Win64, import MUST offer the download first and still allow adding a 64-bit program alone. This includes a game whose 32-bit launcher starts a 64-bit program (PROC-CREATE-6), and a disc's 64-bit setup. The combined Wine installation links the bundled i386 half and the downloaded Win64 half without copying either, and follows updates of both.

Import and launch MUST recognize a bundled Win64 half before the first run and after removal of a separate layer. Neither operation may prompt for a Win64 download while either source is available.

### HOST-RUN-1 Presentation controls
**Rule**: Host volume MUST scale device output without modifying source samples. Fit, integer, stretch and custom modes MUST use the same physical-pixel rectangle for presentation and pointer mapping. Integer mode and the command-line window MUST show each game pixel as the most whole device pixels that fit, else shrink proportionally.
**Applies to**: Launcher, macOS
**Verification**: Test

### HOST-RUN-2 Toggle fast-forward
**Rule**: Toggle mode MUST alternate guest Ctrl presses and releases on physical Ctrl presses, ignoring physical releases. Both Ctrl keys MUST toggle the same guest key. Losing focus or changing modes MUST release latched input.
**Applies to**: Launcher, macOS
**Verification**: Test

### HOST-RUN-3 Scripts on the run page
**Rule**: A script started from the run page MUST run there, its console output shown and a line of input sent on Return. The game screen MUST take over only once the guest shows a frame or a dialog. Play time MUST count from then, and a script that never shows anything MUST NOT count.
**Applies to**: Launcher
**Verification**: Review — the run page and the game screen need the launcher's views, which no test drives.

### HOST-VNDB-1 Metadata association
**Rule**: Links to a work MUST preserve game files, identifiers and display names unless the user explicitly edits the display name. Import MUST list candidates, default to no link and link only the work the user chooses. Links MUST resolve only entries of VNDB, Bangumi and NextMoe on their own sites, and only verified VNDB work IDs may supply reports.
**Applies to**: Launcher
**Verification**: Test

### HOST-VNDB-2 Lookup consent
**Rule**: The launcher MUST NOT look works up by itself before the user allows it in a one-time guide or in Settings; the guide MAY preselect sources, MUST keep an earlier refusal of VNDB and MUST change no source when dismissed. Character lookup MUST require a separate user action and preserve manually entered names.
**Applies to**: Launcher
**Verification**: Review — the launcher frontend has no test that drives the prompt or glossary.

### HOST-VNDB-3 Work key
**Rule**: The VNDB identifier MUST be the key of a linked work. Without one, the entry the user linked at another source MUST be the key. Saved libraries without other sources MUST load unchanged, and entries of unknown sources MUST be skipped.
**Applies to**: Launcher
**Verification**: Test

### HOST-VNDB-4 Matching between sources
**Rule**: The launcher MUST add an entry of another source by itself only on a shared identifier or a confident match. A confident match is the only entry with the exact normalized title and the same year or developer.
**Applies to**: Launcher
**Verification**: Test

### HOST-VNDB-5 Consent for other sources
**Rule**: Consent for VNDB MUST NOT extend to Bangumi or NextMoe: each MUST have its own switch and stay off until the user allows it. The place that allows a source MUST say which identifiers, titles and game names it receives. A search the user starts MUST name the source it asks.
**Applies to**: Launcher
**Verification**: Test

### HOST-VNDB-6 Later VNDB entries
**Rule**: A game linked at another source MUST take a VNDB entry by itself only when identifiers lead there. Joined entries that name different VNDB entries MUST NOT change the key, nor may one matched by title. Taking the entry MUST keep the display name and the cover.
**Applies to**: Launcher
**Verification**: Test

### HOST-VNDB-7 Account connections and play records
**Rule**: Each source MUST have its own account connection and keep its existing metadata consent. Reading or publishing records MUST use the linked work ID and current account. A manual write MUST check for remote changes and preserve fields outside the confirmed edit.
**Applies to**: Launcher
**Verification**: Test

- Bangumi MAY use its account for searches, entry details and character queries only at its API.
- Secrets MUST stay in host memory or device-protected storage and MUST NOT enter save synchronization.
- Only per-game NextMoe opt-in with tracking enabled MAY automatically upload a higher cumulative playtime.
- VNDB notes MUST remain separate from reviews.

### HOST-VNDB-8 Cross-device playtime
**Rule**: Save sync MUST include cumulative and daily playtime by default for matching work keys. Disabling tracking or playtime sync on the device or excluding a game MUST suspend sharing for affected games. Each device MUST publish only its own counters over paired LAN or end-to-end encrypted cloud storage.
**Applies to**: Launcher
**Verification**: Test

- Statistics MUST count each device once across transports and ignore older totals and invalid counters.
- Imported counters MUST leave local sessions and third-party uploads unchanged.
- A failed tracking change MUST leave the last saved setting in effect. Unreadable or unsupported sync state MUST prevent publication and MUST NOT be overwritten with defaults.
- A game without a work key MAY store a sharing preference. It MUST wait for a work key before sharing.

### HOST-UPDATE-1 Update check
**Rule**: The launcher MUST offer manual checks in Settings and check at most once per day in the foreground library when automatic checks are enabled. The check MUST read only the latest hitode-project release and compare its numeric version. External links MUST open only the following destinations.
**Applies to**: Launcher
**Verification**: Test

- VNDB pages
- Bangumi subjects and the personal token page
- NextMoe works on kungal.com and the NextMoe account authorization page
- hitode-project repository, author and community pages

### HOST-UPDATE-2 Signed macOS in-app update
**Rule**: In-app updates MUST download only HTTPS GitHub assets matching the verified release tag. An archive MUST pass hybrid Ed25519 + ML-DSA-87 signature, bundle metadata, and codesign checks before replacing the running bundle. Bundle replacement MUST roll back on failure.
**Applies to**: Launcher, macOS
**Verification**: Test

## Network games

A network game is a folder of sparse files with a server's names, sizes and times. `adv_nt::file::network` fetches what the guest reads, in blocks of 64 KiB.

### HOST-NET-1 Reads on demand

**Rule**: Listing or opening a network game MUST NOT download file contents, except files the host reads itself. A read or a read-only view MUST return the server's bytes. A read or program image that waits for the server MUST suspend only its own guest thread.
**Verification**: Test

Host-read files are program images, fonts, scripts, `.ini` settings and installer state templates with the `save` folder beside them (HOST-SAVE-5). A session downloads them before it starts. Every file keeps the server's time. A fault in a mapped view blocks the machine until its block arrives. A network file that the manifest does not name is an error to read.

### HOST-NET-2 Storage limit

**Rule**: Blocks MUST return their space to the file system, least recently used first, when they exceed the player's limit. Files the host reads itself, blocks a read needs and games the player downloads in full MUST stay. The manifest MUST NOT name a block that the file does not hold, even after a crash.
**Verification**: Test

A block counts with the space the file system allocates for it. Transfers in flight can exceed the limit by one run of blocks for each worker. A single read larger than the limit exceeds it until the read ends. A paused download stays until the player frees it. APFS allocates holes of a few megabytes when it writes a file out. Each save of the manifest frees them again. A store that closes returns to its limit first.

### HOST-NET-3 Local changes

**Rule**: Before the guest changes or renames a network file, the file MUST be complete and become an ordinary local file. The store MUST NOT evict, overwrite, refresh or recreate files that were changed, replaced, renamed or deleted here, in or outside a session. The server's files MUST NOT be written, except saves (HOST-NET-11).
**Verification**: Test

Setting the time or the read-only attribute is a change. Files below a renamed folder still come from the server. An edit outside a session is recognized in a complete file only. A file that moved outside a session is found by its tag and still comes from the server. Of two server names that differ only in case, a case-insensitive file system holds the first.

> Warning: a block that is evicted from, or fetched into, a changed file loses a save.

### HOST-NET-4 Unreachable and changed servers

**Rule**: A read whose bytes cannot be fetched MUST wait and retry, and MUST NOT fail or return other bytes. A server file that differs from the listed version MUST NOT supply bytes until the listing is refreshed. Closing the store MUST end every wait.
**Verification**: Test

A failing file does not hold up the others, and read-ahead that fails is dropped, so an idle game does not call the server. After a WebDAV redirect to another server, or when the server sends neither a tag nor a time, only the file's size tells a change.

### HOST-NET-5 Servers

**Rule**: The launcher MUST read network games over SMB 2 or later and over WebDAV with ranged requests. A redirect MUST NOT take the account to another server. Unencrypted HTTP MUST need the player's consent, on this device too.
**Applies to**: Launcher
**Verification**: Test

A WebDAV server can redirect a read to a cloud drive's own servers. A request that writes follows no redirect. A server that ignores ranges supplies only files that fit into one read.

### HOST-NET-6 Adding and starting

**Rule**: Adding a server folder MUST create a managed copy (HOST-LIB-7) that holds every name and size, and only the contents that the host reads. A cancelled or failed addition, or one that ends without a library entry, MUST leave no copy. SMB and WebDAV MAY fall back to the last listing when the server does not answer and the host-read files are here.
**Applies to**: Launcher
**Verification**: Test

Starts MUST use a current listing unless the fallback above or HOST-NET-17 permits offline play. A listing without files or without the started program counts as no answer. The server's drive may be missing. A program that was replaced here still has to be on the server. The next launcher start removes an addition that never reached the library. An incomplete copy cannot be exported.

### HOST-NET-7 Shared limit

**Rule**: All network games MUST share one storage limit. Starting a game MUST leave it at least half of the limit, taken first from the games played longest ago.
**Applies to**: Launcher
**Verification**: Test

### HOST-NET-8 Server passwords

**Rule**: Passwords MUST be stored apart from the server list and MUST NOT reach the front end, a log or a backup. A password MUST be used only for the address, account and protocol it was entered for.
**Applies to**: Launcher
**Verification**: Test

### HOST-NET-9 Host reads of network files

**Rule**: A save snapshot MUST contain the server's bytes of a file that is not here yet, or fail. It MUST NOT contain the zeros of a missing block. Android's file provider MUST NOT open or rename such a file.
**Applies to**: Launcher
**Verification**: Test

Restoring a snapshot replaces files as a whole, which makes them local (HOST-NET-3).

### HOST-NET-10 Saves shared with the server's folder

**Rule**: A start MUST take saves that changed only on the server, and the end of play MUST send saves that changed only here. All saves of a game MUST go one way together. When both sides changed, the start MUST stop until the player chooses a side, and the replaced side MUST be backed up first.
**Applies to**: Launcher
**Verification**: Test

This is for a PC that plays the original game in the same folder. Each side is compared with the files that both sides had last, by contents before anything is replaced. A file with other times but the same bytes did not change. The saves of a game that syncs are whole files here, and only an exchange takes newer ones, never a refresh of the listing. An exchange sends the saves as they were when it read them, so the next session need not wait. A choice holds only for the contents that the player was asked about. A server that does not answer never holds up a start. Saves count as unsent from the start of play, because the system can end the launcher at any time. The launcher sends unsent saves when it starts, on request, when syncing is turned on, or at the next start or end of the game. While both sides differ, nothing is written. The set in use when syncing begins belongs to the server. Other sets and temporary sets are not synced.

### HOST-NET-11 What reaches the server

**Rule**: Only tracked saves inside the game's folder MUST be written to the server, and never programs, game assets or files above 32 MB. A file MUST be complete beside its target, and the target unchanged, before it takes the target's place in one step. Deletions MUST NOT be sent.
**Applies to**: Launcher
**Verification**: Test

The player can turn this off for each game, when adding it and later. Each upload has a name that no other device uses. When one file of a save cannot take its place, those before it go back. A leftover of a lost connection is deleted by the next exchange of the device that made it. Two names that Windows does not tell apart stop the exchange. Saves on drive C and in the registry stay on this device. A folder without the game's program receives nothing: its drive may be missing. Between the last check and the replacement, a save on the PC can still be lost, because neither protocol joins the two steps.

### HOST-NET-12 Paired library sessions

**Rule**: Library clients MUST negotiate support over an authenticated LAN connection before sending library requests. Peers without that capability retain save sync. A read MUST name an opaque file version and request at most 128 ranges totalling at most 1 MiB, with no incoming binary body.
**Applies to**: Launcher
**Verification**: Test

### HOST-NET-13 Paired Windows game catalog

**Rule**: Windows MUST share current and future compatible games for play and download with newly paired non-Windows devices by default. A Windows catalog MUST list only the games shared with that peer, without host paths, and reject a replaced game directory. A revoked grant or unpaired device MUST lose access on subsequent requests, including requests on open connections.
**Applies to**: Launcher, Windows
**Verification**: Test

Owners MUST be able to revoke sharing per device or game. Unpairing MUST clear all grants and overrides.

### HOST-NET-14 Cross-device program checks

**Rule**: Windows MUST report architecture, code page and static OpenGL, disc and registry hints without executing files. Only supported x86 and x64 programs qualify for translated play. Checks MUST NOT prevent native play.
**Applies to**: Launcher, Windows
**Verification**: Test

Play and download grants, including invitations, MUST check for x86 or x64 and code page 932, 936 or 950. Other games remain browsable. The launcher MUST mark x64 programs as experimental. A receiver without the Win64 half offers it at launch (HOST-LIB-18). Static OpenGL, disc and registry hints are advisory.

The launcher checks visible rows as the sharing list opens. Until a program qualifies, only browsing or revocation is available. A grant change still checks the current executable.

### HOST-NET-15 Paired game files

**Rule**: Each request MUST recheck its grant, edition and selected file versions. Servers MUST exclude reparse points, shared links, tracked saves and private application data. Downloads require permission, and changed or missing files MUST fail the read.
**Applies to**: Launcher, Windows
**Verification**: Test

### HOST-NET-16 Receiving paired games

**Rule**: Receivers MUST validate catalog pages, relative paths, versions and byte counts before trusting a paired source. The existing sparse store MUST keep local edits and never write saves to the published folder. Only a supported program may enter the library.
**Applies to**: Launcher, macOS / iOS / Android
**Verification**: Test

### HOST-NET-17 Offline paired copies

**Rule**: Offline transfers MUST batch bounded missing ranges, preserve completed blocks across cancellation and reject truncated replies. Only complete, retained copies may play offline or acknowledge an offer. Releasing a download MUST preserve local edits and saves.
**Applies to**: Launcher, macOS / iOS / Android
**Verification**: Test

### HOST-NET-18 Paired editions and identity

**Rule**: Receivers MUST bind copies by peer and share, and import only validated artwork and work identifiers. Switching editions MUST be explicit and preserve local identity, save history and settings. An interrupted upgrade MUST block play until repaired.
**Applies to**: Launcher, macOS / iOS / Android
**Verification**: Test

Retained copies MUST reuse unchanged cached blocks and fetch missing ranges with download permission before committing an edition.

Edition identifiers MUST reflect changes to shared resources as well as the program. A receipt for an earlier edition MUST NOT acknowledge an updated invitation.
