<p align="center">
  <img src="apps/adv-launcher/src-tauri/icons/128x128.png" width="96" height="96" alt="Hitode">
</p>

<h1 align="center">Hitode</h1>

<p align="center">
  Run the original Windows releases of visual novels on Mac, iPhone, iPad and Android.<br>
  English · <a href="README.zh-CN.md">简体中文</a>
</p>

<p align="center">
  <a href="https://t.me/hitode_project"><img src="https://img.shields.io/badge/Telegram-Channel-26A5E4?logo=telegram&amp;logoColor=white" alt="Telegram channel"></a>
  <img src="https://img.shields.io/badge/QQ_Group-1131842713-12B7F5" alt="QQ group: 1131842713">
</p>

> [!IMPORTANT]
> Hitode is under active development. Compatibility still varies by engine and game: you may run into crashes, missing features or breaking changes.

How many steps does it take to put an elephant in a fridge? Open the door, put it in, close the door. Hitode wants playing a visual novel on a Mac or a mobile device to take three steps as well: pick the game folder, press Start, play.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/requirements-dark.svg">
  <img src="docs/images/requirements-light.svg" width="760" alt="System requirements from a game box, corrected by hand: Windows 98/Me/2000/XP becomes macOS, iOS and Android; Pentium III becomes ARM64; DirectX 9.0c becomes Metal and Vulkan; installing from the CD-ROM becomes picking a folder and pressing Start.">
</picture>

## Features

**One high-performance, power-efficient runtime for ARM platforms**
- macOS (Apple silicon), iOS / iPadOS and Android share one runtime. Its custom x86 → ARM64 JIT compiles straight to ARM64 machine code, promotes hot loops through an SSA IR optimizer, and runs in a single process without cross-core TSO barriers—so one optimization helps all three platforms.
- Native Metal on Apple platforms and Vulkan on Android, with damage-based drawing, damage-limited GPU upscaling and frame reuse to keep power draw and heat low.

**Compatible with the original games**
- The original exe, DLLs and translation patches run directly. No port is needed, and no particular engine is assumed.
- Hitode does not rebuild all of Windows. It implements the system features visual novels actually use, faithful to how Windows defines them. Fixes go into that shared behavior, so every game adapted helps the next game that needs the same feature.
- Patch-friendly: translation patches often rewrite import tables, function prologues or COM vtables. Every fast path detects such rewrites and falls back to the general path, so the patch still takes effect.
- Text encoding is detected per game (Japanese / Simplified Chinese), with Traditional Chinese (Big5) selectable. Supports bundled video playback, registry import, and disc images (up to four mounted ISO, UDF, BIN/CUE, CCD, MDS/MDF or NRG images, with disc install and in-game swapping).

**Player**
- Library with folder scanning, disc installation, metadata and covers from [VNDB](https://vndb.org/), [NextMoe](https://developer.nextmoe.dev/docs) or [Bangumi](https://bgm.tv/), and play statistics.
- Automatic save and registry tracking, multiple save sets and backups, and end-to-end encrypted sync over LAN or cloud (S3 / WebDAV).
- Live subtitles read dialogue from the running game with adapted LunaHook engine readers, H-Codes or GDI text. Optional translation uses your own OpenAI, Gemini, Claude or compatible service, with glossaries and character names per game.
- Built-in GPU upscaling filters (Anime4K, CuNNy, ArtCNN, k7_modernAnime), gamepad mapping, and mobile touch gestures with custom on-screen keys.

<p>
<a href="docs/images/launcher-desktop-light.webp"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/launcher-desktop-dark.webp">
  <img src="docs/images/launcher-desktop-light.webp" width="230" height="144" alt="The launcher on desktop: library grid with sample entries and detail panel">
</picture></a>
<a href="docs/images/launcher-saves-light.webp"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/launcher-saves-dark.webp">
  <img src="docs/images/launcher-saves-light.webp" width="230" height="144" alt="Save sets, pinned backups, and cross-device sync">
</picture></a>
<a href="docs/images/launcher-stats-light.webp"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/launcher-stats-dark.webp">
  <img src="docs/images/launcher-stats-light.webp" width="230" height="144" alt="Play statistics chart and per-game ranking">
</picture></a>
<a href="docs/images/launcher-phone-light.webp"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/launcher-phone-dark.webp">
  <img src="docs/images/launcher-phone-light.webp" width="67" height="144" alt="The launcher on a phone: library grid with sample entries">
</picture></a>
</p>

## Which games run

Hitode does not target particular games or engines. It implements the system features 32-bit Windows visual novels commonly use: GDI, DirectDraw, Direct3D 7, 9, 10 and 11 (with DXGI), DirectSound, DirectMusic (MIDI), XAudio2, WASAPI, OpenAL, DirectInput, and video through DirectShow, Windows Media and VfW. A game built on these has a chance to run as it is, whether it uses a commercial engine, any version of one, or a brand's in-house engine.

Not supported: 64-bit programs; programs that use Direct3D 12, Vulkan or OpenGL; programs that only run after bypassing a protector or DRM.

To find out whether your game runs, import it and try. If it will not start, freezes, crashes, stutters or drains the battery, [tell us](https://github.com/hitode-project/hitode/issues/new?template=game-issue.yml) which game and what happened, ideally with the anonymous report the launcher creates. Issues with the same cause are grouped together, and the fix goes into the shared behavior, so one fix helps every similar game. Known problems are in the [issue list](https://github.com/hitode-project/hitode/issues?q=label%3Acompatibility); share the games that play well in [Discussions](https://github.com/hitode-project/hitode/discussions).

You can also review the raw data in **Report a problem** and choose **Send anonymously**. Reports go to private storage at `reports.hitode.moe` and expire after 90 days. Leave personal information out of the notes.

For a private reply, choose **Email feedback** in the report form or a saved crash. Review the draft and attach the exported report in your mail app. The maintainer sees your sender address. Withdrawing an anonymous submission does not recall a separate email.

Open **Settings → Feedback and privacy → Report history** on the same device to withdraw a submission or review a local crash before sending it. Clearing local crash reports leaves submissions intact. Clearing app data removes the withdrawal credentials. Withdrawal leaves any GitHub issues you posted separately intact.

## Platforms

| Platform | Status | Notes |
|---|---|---|
| macOS (Apple silicon) | Supported | |
| Android (ARMv8-A, 64-bit) | Supported | |
| iOS / iPadOS | Supported | Targets iOS / iPadOS 16.2 and later on A12 or newer. Sideloading and JIT setup depend on the system version. See [the iOS guide](docs/ios.zh-CN.md) (Chinese) |

## Download

Builds for each platform are on [GitHub Releases](https://github.com/hitode-project/hitode/releases).
<!-- 【待补】mainland China mirror -->

## How it works

Hitode has two parts: a **runtime** that runs Windows programs, and a **player** that hosts it on each platform.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/architecture-dark.svg">
  <img src="docs/images/architecture-light.svg" width="760" alt="Architecture: the original game and Hitode share one process and run on several threads. Host-native code runs the experience (audio, video, graphics), the system (NT kernel, Wine server, drivers) and execution (x86 to ARM64 JIT, native bodies); Wine covers the long tail. Hitode runs on macOS, iOS and Android.">
</picture>

The approach follows console emulators: the game's own code runs unchanged, and Hitode provides the "hardware" it expects, namely a subset of Windows, graphics, audio and video devices, time and threads.

Windows behavior comes from Wine, built together with the rest of Hitode; its modules run as guest code and cover the long tail. Everything the player feels is host code: audio mixing, MIDI, video decoding, DirectDraw and Direct3D (7, 9, 10 and 11), and the timing of all of them. The NT kernel, the Wine server and the drivers run in the same process, so the layers call each other directly. Where a Wine function's bytes are verified unchanged, a native body may run it as host code with the same result.

The runtime also runs without the launcher. `adv-run` is its command-line entry point, for debugging and automated tests.

[ARCHITECTURE.md](ARCHITECTURE.md) maps the code: which layers exist, how they connect and where to look for details. The rules every part must follow are in [docs/spec/](docs/spec/README.md), and switches and options are listed in [docs/configuration.md](docs/configuration.md).

## How it compares

| | Kirikiroid2, ONScripter and similar | Winlator, CrossOver and similar | Hitode |
|---|---|---|---|
| Games | Specific engines | Most Windows programs | 32-bit visual novel engines |
| Platforms | Varies per port | Mostly one platform per project | macOS, iOS / iPadOS and Android on one core |
| Needs a port | Often | No | No |
| Original and translation patches | Depends on the port | Yes | Yes |
| Setup | Easy | Versions and settings often tuned per game | Pick a folder |
| Audio, video & power | Native in the port | Wine's general-purpose drivers, full-frame rendering | Native on the host, damage-based drawing & upscaling |
| Cross-device saves | Manual | Manual | Built-in LAN & encrypted cloud sync |

Hitode sits between the two: it loads the original program and patches as they are, takes the long tail of Windows behavior from Wine, and runs audio, video and graphics, the parts players feel directly, natively on the host. Every part is built and released together, so a compatibility problem is fixed once, in code, for every game and platform, without per-game settings.

## Building

You need stable Rust and Python 3; the launcher also needs Node.js and pnpm, and video playback needs FFmpeg 8.

```sh
cargo build --release -p adv-run
./target/release/adv-run --help
```

The launcher, builds with media, the player on each platform and macOS packaging are covered in [docs/building.md](docs/building.md). Neither the repository nor any build contains game files.

## Contributing

Feedback and contributions are welcome:

- **Game problems**: use the "game issue" template, naming the game and what happens; the report the launcher saves helps. Search for the game first, and reply there if it is already reported.
- **Player (launcher UI, new features)**: UI improvements, controls, metadata and quality-of-life features are the most approachable place to start. Issues and pull requests are welcome.
- **Runtime: engine and game support**: changes go into the shared Windows behavior, never workarounds for a single game. Each behavior implemented helps every game that uses it, so supporting the next game keeps getting cheaper.
- **Runtime: performance**: optimizations of the CPU, devices and presentation are welcome.
- **Changes across layers or to a contract** (contracts are in [docs/spec/](docs/spec/README.md)): please open an issue to discuss first.

Read [CONTRIBUTING.md](CONTRIBUTING.md) before you start. Do not commit files, screenshots or traces of commercial games.

## Acknowledgements

Hitode would not exist without these projects.

**Runtime**

- [Wine](https://www.winehq.org/): Windows behavior comes from its modules, which run as guest code, and its server runs inside Hitode. Its source and tests have long been our main reference for how Windows behaves.
- [FreeType](https://freetype.org/): rasterizes the games' text.
- [iced-x86](https://github.com/icedland/iced): the x86 decoder under our CPU.
- [Unicorn](https://www.unicorn-engine.org/) and [QEMU](https://www.qemu.org/): the reference CPUs our tests compare against.
- [SingleStepTests/80386](https://github.com/SingleStepTests/80386): per-instruction test vectors.
- [Berkeley SoftFloat](http://www.jhauser.us/arithmetic/SoftFloat.html): the basis of our x87 floating point.
- Microsoft's [Win32Metadata](https://github.com/microsoft/win32metadata) provides the API signatures; the hook tests use [Detours](https://github.com/microsoft/Detours) and [MinHook](https://github.com/TsudaKageyu/minhook).

**Player**

- [StikDebug](https://github.com/StikDebug/StikDebug) and [idevice](https://github.com/jkcoxson/idevice): JIT on iPhone and iPad without a computer.
- [Moonlight](https://moonlight-stream.org/): the timing of our touch gestures follows its implementation.
- [Magpie](https://github.com/Blinue/Magpie): our upscaling shaders are ported from it; the originals are [Anime4K](https://github.com/bloc97/Anime4K), [CuNNy](https://github.com/funnyplanter/CuNNy), [ArtCNN](https://github.com/Artoriuz/ArtCNN) and k7_modernAnime from [mpv_PlayKit](https://github.com/hooke007/mpv_PlayKit).
- [OxiSynth](https://github.com/PolyMeilex/OxiSynth) and the FluidR3 Mono SoundFont: MIDI music synthesis.
- [OpenAL Soft](https://openal-soft.org/): OpenAL audio support in the bundled Wine runtime.
- [FFmpeg](https://ffmpeg.org/) and Xiph's [libtheora](https://www.theora.org/): playback of the games' own videos.

We also use [Symphonia](https://github.com/pdeljanov/Symphonia), [cpal](https://github.com/RustAudio/cpal), [encoding_rs](https://github.com/hsivonen/encoding_rs), [corosensei](https://github.com/Amanieu/corosensei), [Tauri](https://tauri.app/) and [Svelte](https://svelte.dev/).

The name comes from the wooden starfish (*hitode*) that Fuko Ibuki carves one by one and gives to everyone in *CLANNAD*. We want to hand these old games, one by one, to more people too.

## Disclaimer

Hitode is an independent project. It is not affiliated with, endorsed by or sponsored by the developers or rights holders of any game engine or game, or any other trademark or copyright owner mentioned here. All trademarks belong to their respective owners.

Hitode contains no game data. Please use copies of games you obtained legally.

## License

Copyright © 2026 [ttyymm233](https://github.com/ttyymm233) and the Hitode contributors.

Hitode is released under the [GNU General Public License, version 3 or any later version](COPYING). Anyone may use, modify and redistribute it, including for a fee, but distributing binaries requires providing the complete corresponding source under the same license.

`crates/adv-unicorn` links Unicorn, which is GPLv2-only and incompatible with GPLv3. It is used only as a test dependency, binaries linking it are not distributed, and `tools/layering/check_layers.py` keeps it out of release builds.

Third-party parts keep their own licenses:

- [LunaHook32.dll](docs/building.md#text-reader-dll) is Hitode's adaptation of LunaHook from [LunaTranslator](https://github.com/HIllya51/LunaTranslator) by HIllya51 and contributors under [GPLv3](https://github.com/HIllya51/LunaTranslator/blob/1cafa7beee2548a8ad82ff26151bab092378fc88/LICENSE). Builds with the reader include its license and attribution under `share/hitode/licenses/LunaHook/`.
- `crates/adv-cpu-core/softfloat`: Berkeley SoftFloat 3e, BSD-3-Clause.
- `vendor/cpal` (Apache-2.0), `vendor/naga` (Apache-2.0 OR MIT) and `vendor/symphonia-codec-adpcm` (MPL-2.0): patched upstream code.
- `vendor/libtheora`: the decoder of Xiph libtheora 1.2.0, BSD-3-Clause, with local changes; see its `NOTICE`.
- `vendor/wine`: the server of Wine 11.0 and the headers it includes, the `l_intl.nls` table the server loads at startup, and the `ntsyscalls.h` system call table, LGPL-2.1-or-later, unmodified; see its `NOTICE`.
- `crates/adv-unix/freetype`: the FreeType ftgrays rasterizer, used under the FreeType License (FTL); see its `LICENSE.TXT`.
- `vendor/fluidr3mono`: the FluidR3 Mono GM SoundFont, MIT; see its `LICENSE`.
- `vendor/opencc`: OpenCC character dictionaries, Apache-2.0; see its `NOTICE`.
- `vendor/upscaling`: upscaling shader sources, under GPL-3.0 and each original's license (MIT for Anime4K); see its `NOTICE`.

The Wine modules in release packages are an i386 build of Wine 11.0, LGPL-2.1-or-later; the build scripts are in `tools/wine/`.
