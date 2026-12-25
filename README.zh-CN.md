<p align="center">
  <img src="apps/adv-launcher/src-tauri/icons/128x128.png" width="96" height="96" alt="Hitode">
</p>

<h1 align="center">Hitode</h1>

<p align="center">
  在 Mac、iPhone、iPad 和 Android 上直接运行 Windows 版视觉小说的原版程序。<br>
  <a href="README.md">English</a> · 简体中文
</p>

<p align="center">
  <a href="https://t.me/hitode_project"><img src="https://img.shields.io/badge/Telegram-Channel-26A5E4?logo=telegram&amp;logoColor=white" alt="Telegram 频道"></a>
  <img src="https://img.shields.io/badge/QQ_Group-1131842713-12B7F5" alt="QQ 群：1131842713">
</p>

> [!IMPORTANT]
> Hitode 仍处于活跃开发阶段，不同引擎和游戏的兼容情况仍在持续完善中，使用过程中仍可能遇到崩溃、功能缺失或不兼容的改动。

把大象装进冰箱要几步？打开冰箱，放进去，关上。Hitode 想让在 Mac 和移动设备上玩 galgame 也只要三步：选中游戏文件夹，点开始，玩。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/requirements-dark.zh-CN.svg">
  <img src="docs/images/requirements-light.zh-CN.svg" width="760" alt="游戏盒背面的运行环境表，被红笔改过：Windows 98/Me/2000/XP 改成 macOS、iOS 和 Android；Pentium III 改成 ARM64；DirectX 9.0c 改成 Metal 和 Vulkan；安装和插入光盘改成选文件夹，点开始。">
</picture>

## 特性

**高性能、低功耗的共享转译核心**
- macOS（Apple 芯片）、iOS / iPadOS 和 Android 共用同一个运行核心。自研 x86 → ARM64 JIT 直译 ARM64 机器码，热点循环再升入 SSA IR 优化层，同进程直调并省去跨核内存屏障开销；一处优化，三个平台同时受益。
- 图形走各平台原生后端（Apple 平台用 Metal，Android 用 Vulkan），配合损伤绘制、损伤区域增量超分与帧间复用，在保持画质的同时降低功耗与发热。

**兼容原版游戏**
- 原版 exe、DLL 和本地化补丁直接运行，不需要移植版，也不绑定某个引擎。
- 不重建整个 Windows，只实现视觉小说实际用到的系统功能，并按 Windows 的定义行为忠实实现。修复都放进通用行为里，每适配一个游戏，后面用到同样功能的游戏都会受益。
- 对补丁友好：本地化补丁常常改写导入表、函数开头或 COM 虚表。所有加速路径都会检测这类改写，发现后回到通用路径，补丁照常生效。
- 文字编码按游戏自动识别（日文 / 简体中文），也可切换繁体中文（Big5）；支持视频播放、注册表导入，以及光盘镜像安装与多盘挂载（最多 4 张，支持 ISO、UDF、BIN/CUE、CCD、MDS/MDF、NRG，游玩中可换盘）。

**播放器**
- 游戏库支持文件夹扫描、从光盘安装，关联 [VNDB](https://vndb.org/)、[NextMoe](https://developer.nextmoe.dev/docs) 或 [Bangumi](https://bgm.tv/) 的资料与封面，并记录游玩统计。
- 自动追踪游戏存档与注册表，支持多存档集与备份，以及局域网和云端（S3 / WebDAV）端到端加密同步。
- 实时字幕从运行中的游戏读取对白，来源包括适配的 LunaHook 引擎读取器、H-Code 和 GDI 文本；可选翻译使用你自己的 OpenAI、Gemini、Claude 或兼容服务，并支持按游戏设置术语表和人名表。
- 内置 Anime4K、CuNNy、ArtCNN、k7_modernAnime 超分滤镜；支持自定义手柄映射，以及移动端触控手势与自定义屏幕按键。

<p>
<a href="docs/images/launcher-desktop-light.zh-CN.webp"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/launcher-desktop-dark.zh-CN.webp">
  <img src="docs/images/launcher-desktop-light.zh-CN.webp" width="230" height="144" alt="桌面端启动器：示例条目的游戏库和详情面板">
</picture></a>
<a href="docs/images/launcher-saves-light.zh-CN.webp"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/launcher-saves-dark.zh-CN.webp">
  <img src="docs/images/launcher-saves-light.zh-CN.webp" width="230" height="144" alt="多存档集管理、备份与跨设备同步">
</picture></a>
<a href="docs/images/launcher-stats-light.zh-CN.webp"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/launcher-stats-dark.zh-CN.webp">
  <img src="docs/images/launcher-stats-light.zh-CN.webp" width="230" height="144" alt="游玩统计图表与按作品排行">
</picture></a>
<a href="docs/images/launcher-phone-light.zh-CN.webp"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/launcher-phone-dark.zh-CN.webp">
  <img src="docs/images/launcher-phone-light.zh-CN.webp" width="67" height="144" alt="手机上的启动器：示例条目的游戏库">
</picture></a>
</p>

## 能玩哪些游戏

Hitode 不针对某个游戏或引擎做适配，而是实现 32 位 Windows 视觉小说常用的系统功能：GDI、DirectDraw、Direct3D 7 / 9 / 10 / 11（含 DXGI）、DirectSound、DirectMusic（MIDI）、XAudio2、WASAPI、OpenAL、DirectInput，以及 DirectShow、Windows Media 和 VfW 视频。只要游戏建立在这些功能之上，不论是商业引擎、引擎的哪个版本，还是品牌自研的引擎，都有机会直接运行。

不支持：64 位程序；使用 Direct3D 12、Vulkan 或 OpenGL 的程序；需要绕过保护壳或 DRM 才能运行的程序。

想知道自己的游戏能不能玩，直接导入试试就好。进不去、卡死、闪退、卡顿或者耗电异常，欢迎[告诉我们](https://github.com/hitode-project/hitode/issues/new?template=game-issue.yml)哪款游戏、出了什么问题，附上启动器生成的匿名报告更好。我们会把同一原因的问题归到一起，修复放进通用行为，一处修好，同类游戏都会受益。已知问题见 [issue 列表](https://github.com/hitode-project/hitode/issues?q=label%3Acompatibility)；能玩的游戏欢迎到 [Discussions](https://github.com/hitode-project/hitode/discussions) 分享。

也可以在启动器的「报告问题」中检查原始数据，选择「匿名提交」。报告会发送到 `reports.hitode.moe` 的私有存储，设置为 90 天后过期。请勿在备注中填写个人信息。

想私下沟通，可以在报告页或本地崩溃记录里选择「邮件反馈」。检查草稿后，在自己的邮件应用中附上导出的报告并发送。维护者能看到你的发件邮箱并回复。撤回匿名报告不会撤回邮件。

打开同一台设备的「设置 → 反馈与隐私 → 报告记录」，可以撤回已提交的报告，也可以预览并匿名提交本地崩溃报告。清空本地崩溃记录不会撤回已提交的报告。清除应用数据会丢失撤回凭证，已单独发布的 GitHub 问题不受撤回影响。

## 支持的平台

| 平台 | 状态 | 说明 |
|---|---|---|
| macOS（Apple 芯片） | 支持 | |
| Android（ARMv8-A，64 位） | 支持 | |
| iOS / iPadOS | 支持 | 最低目标为 iOS / iPadOS 16.2、A12 芯片。安装和开启 JIT 的方式取决于系统版本。安装方法见 [iOS 教程](docs/ios.zh-CN.md) |

## 下载

各平台的安装包见 [GitHub Releases](https://github.com/hitode-project/hitode/releases)。
<!-- 【待补】国内镜像 -->

## 工作原理

Hitode 分为两部分：一个运行 Windows 程序的**运行时核心**，以及在各平台上承载它的**播放器**。

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/architecture-dark.zh-CN.svg">
  <img src="docs/images/architecture-light.zh-CN.svg" width="760" alt="架构图：原版游戏和 Hitode 在同一个进程里，分多个线程运行。体验（音频、视频、图形）、系统（NT 内核、Wine server、驱动）和执行（x86 到 ARM64 JIT、原生函数体）由宿主原生实现，Wine 负责长尾兼容。Hitode 运行在 macOS、iOS 和 Android 上。">
</picture>

思路借鉴主机模拟器：游戏自己的代码原样运行，Hitode 只提供它期待的“硬件”，也就是 Windows 的一个子集、图形音频视频设备、时间和线程。

Windows 行为来自随 Hitode 一起构建的 Wine，它的模块作为 guest 代码运行，负责长尾兼容。玩家能感受到的部分全部是宿主代码：混音、MIDI、视频解码、DirectDraw 与 Direct3D（7、9、10、11），以及它们的计时。NT 内核、Wine server 和驱动都在同一个进程里，层与层直接调用。字节经过校验、确认未被改动的 Wine 函数，可以由原生函数体以宿主代码执行，结果完全相同。

核心也可以脱离启动器单独运行，`adv-run` 是它的命令行入口，便于调试和自动化测试。

[ARCHITECTURE.md](ARCHITECTURE.md) 是代码地图：有哪些层、怎么连接、细节去哪里看。各部分必须遵守的规则在 [docs/spec/](docs/spec/README.md)，开关和选项列在 [docs/configuration.md](docs/configuration.md)。

## 和其他方案的区别

| | Kirikiroid2、ONScripter 等 | Winlator、CrossOver 等 | Hitode |
|---|---|---|---|
| 支持的游戏 | 特定引擎 | 大多数 Windows 程序 | 32 位视觉小说引擎 |
| 平台覆盖 | 视各移植项目而定 | 通常偏向单一平台 | macOS、iOS / iPadOS、Android 同源核心 |
| 需要移植版 | 往往需要 | 不需要 | 不需要 |
| 原版与汉化补丁 | 视移植情况 | 可以 | 可以 |
| 上手 | 简单 | 常要按游戏调整版本和设置 | 选文件夹即可 |
| 音画与功耗 | 移植版原生实现 | Wine 通用驱动、整帧渲染 | 宿主原生实现，支持损伤绘制与增量超分 |
| 跨设备存档 | 手动拷贝 | 手动拷贝 | 内置局域网与端到端加密云端同步 |

Hitode 介于两者之间：照常加载原版程序和补丁，Windows 的长尾行为交给 Wine，玩家能直接感受到的音频、视频和图形由宿主原生实现。所有部分一起构建、一起发布，兼容问题在代码里修一次，所有游戏和平台一起受益，不必为每个游戏单独调设置。

## 构建

需要 Rust stable 和 Python 3；启动器另需 Node.js 和 pnpm，视频播放需要 FFmpeg 8。

```sh
cargo build --release -p adv-run
./target/release/adv-run --help
```

启动器、带媒体的构建、各平台播放器和 macOS 打包见 [docs/building.md](docs/building.md)（英文）。仓库和任何构建都不包含游戏文件。

## 参与开发

欢迎反馈和贡献：

- **游戏问题**：用 issue 里的“游戏问题”模板，写明哪款游戏、什么现象；能附上启动器保存的报告更好。提交前先搜一下游戏名，已有就在那里回复。
- **播放器（启动器界面、新功能）**：界面体验、操控与资料管理等功能是上手门槛最低的入口，欢迎直接提 issue 或 PR。
- **核心：引擎和游戏适配**：修改放进通用的 Windows 行为里，不针对单个游戏绕过。每实现一项行为，所有用到它的游戏都会受益，适配下一个游戏的成本会越来越低。
- **核心：性能调优**：欢迎 CPU、设备和画面呈现方面的优化。
- **跨层或改变契约的改动**（契约见 [docs/spec/](docs/spec/README.md)）：请先开 issue 讨论。

动手前请先读 [CONTRIBUTING.md](CONTRIBUTING.md)。请勿提交商业游戏的文件、截图或 trace。

## 致谢

没有这些项目就没有 Hitode。

**运行核心**

- [Wine](https://www.winehq.org/)：Windows 行为来自它的模块，这些模块作为 guest 代码运行；它的服务端也在 Hitode 内运行。它的源码和测试一直是我们了解 Windows 的主要参考。
- [FreeType](https://freetype.org/)：游戏里的文字由它栅格化。
- [iced-x86](https://github.com/icedland/iced)：我们 CPU 底下的 x86 解码器。
- [Unicorn](https://www.unicorn-engine.org/) 和 [QEMU](https://www.qemu.org/)：测试用来对照的参考 CPU。
- [SingleStepTests/80386](https://github.com/SingleStepTests/80386)：逐条指令的测试向量。
- [Berkeley SoftFloat](http://www.jhauser.us/arithmetic/SoftFloat.html)：我们 x87 浮点的基础。
- 微软的 [Win32Metadata](https://github.com/microsoft/win32metadata) 提供 API 签名；hook 测试用到了 [Detours](https://github.com/microsoft/Detours) 和 [MinHook](https://github.com/TsudaKageyu/minhook)。

**各平台的播放器**

- [StikDebug](https://github.com/StikDebug/StikDebug) 和 [idevice](https://github.com/jkcoxson/idevice)：让 iPhone 和 iPad 不借助电脑也能开启 JIT。
- [Moonlight](https://moonlight-stream.org/)：触控手势的时序参照它的实现。
- [Magpie](https://github.com/Blinue/Magpie)：超分着色器移植自它，原作是 [Anime4K](https://github.com/bloc97/Anime4K)、[CuNNy](https://github.com/funnyplanter/CuNNy)、[ArtCNN](https://github.com/Artoriuz/ArtCNN) 和 [mpv_PlayKit](https://github.com/hooke007/mpv_PlayKit) 的 k7_modernAnime。
- [OxiSynth](https://github.com/PolyMeilex/OxiSynth) 和 FluidR3 Mono 音色库：MIDI 音乐的合成。
- [OpenAL Soft](https://openal-soft.org/)：内置 Wine 运行时中的 OpenAL 音频支持。
- [FFmpeg](https://ffmpeg.org/) 和 Xiph 的 [libtheora](https://www.theora.org/)：播放游戏自带的视频。

我们还用到了 [Symphonia](https://github.com/pdeljanov/Symphonia)、[cpal](https://github.com/RustAudio/cpal)、[encoding_rs](https://github.com/hsivonen/encoding_rs)、[corosensei](https://github.com/Amanieu/corosensei)、[Tauri](https://tauri.app/) 和 [Svelte](https://svelte.dev/)。

名字取自《CLANNAD》里伊吹风子一个个亲手雕、送给大家的木海星（ヒトデ）。我们也想把这些老游戏，一份份送到更多人手里。

## 声明

Hitode 是独立项目，与任何游戏引擎或游戏的开发者、权利方，以及本文提到的其他商标或版权所有者均无关联，也未获得其认可或赞助。所有商标归各自所有者所有。

Hitode 不包含任何游戏数据，请使用您合法取得的游戏副本。

## 许可证

Copyright © 2026 [ttyymm233](https://github.com/ttyymm233) 与 Hitode 贡献者。

Hitode 以 [GNU 通用公共许可证第 3 版或任何更新版本](COPYING)发布。任何人都可以使用、修改和再分发，包括收费分发；但分发二进制时必须同时以同一许可证提供完整的对应源码。

`crates/adv-unicorn` 链接了 GPLv2-only 的 Unicorn，与 GPLv3 不兼容。它只作为测试依赖使用，链接了它的二进制不对外分发；`tools/layering/check_layers.py` 保证它不进入发行构建。

第三方部分保留各自的许可证：

- [LunaHook32.dll](docs/building.md#text-reader-dll) 是 LunaHook 的 Hitode 适配版。LunaHook 来自 HIllya51 与贡献者开发的 [LunaTranslator](https://github.com/HIllya51/LunaTranslator)，遵循 [GPLv3](https://github.com/HIllya51/LunaTranslator/blob/1cafa7beee2548a8ad82ff26151bab092378fc88/LICENSE)。包含此模块的构建在 `share/hitode/licenses/LunaHook/` 中保留了原始许可证和署名。
- `crates/adv-cpu-core/softfloat`：Berkeley SoftFloat 3e，BSD-3-Clause。
- `vendor/cpal`（Apache-2.0）、`vendor/naga`（Apache-2.0 OR MIT）和 `vendor/symphonia-codec-adpcm`（MPL-2.0）：打过补丁的上游代码。
- `vendor/libtheora`：Xiph libtheora 1.2.0 解码部分，BSD-3-Clause，有本地修改，见其 `NOTICE`。
- `vendor/wine`：Wine 11.0 的服务端及其包含的头文件、服务端启动时加载的 `l_intl.nls`，以及 `ntsyscalls.h` 系统调用表，LGPL-2.1-or-later，未修改，见其 `NOTICE`。
- `crates/adv-unix/freetype`：FreeType 的 ftgrays 光栅器，按 FreeType License（FTL）使用，见其 `LICENSE.TXT`。
- `vendor/fluidr3mono`：FluidR3 Mono GM 音色库，MIT，见其 `LICENSE`。
- `vendor/opencc`：OpenCC 字符字典，Apache-2.0，见其 `NOTICE`。
- `vendor/upscaling`：超分着色器源码，GPL-3.0 与各原作的许可证（Anime4K 为 MIT），见其 `NOTICE`。

发行包内的 Wine 模块是 Wine 11.0 的 i386 构建，LGPL-2.1-or-later，构建脚本在 `tools/wine/`。
