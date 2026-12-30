# 在 iPhone 和 iPad 上安装 Hitode

读完这篇，你可以在 iPhone 或 iPad 上安装 Hitode，开启 JIT 加速，并导入自己的游戏。

## 支持的设备

最低系统版本为 iOS / iPadOS 16.2，芯片要求 A12 或更新。

## iOS / iPadOS 16.2 至 17.3.1

这一段系统需要从外部工具启用 JIT。设置页的「JIT 加速」显示「已启用」后，再启动游戏。

| 系统 | 开启 JIT |
|---|---|
| 16.2–16.6.1、16.7 RC（20H18）、17.0 | 已装 [TrollStore 2.0.12 或更新版本](https://github.com/opa334/TrollStore/releases/tag/2.0.12) 的设备：导入 Hitode 的 TrollStore 包，在 TrollStore 的应用列表中点按 Hitode，选择 **Open with JIT**。每次彻底退出 Hitode 后都要这样启动。 |
| 16.x 其余版本 | 用开发签名安装，按 [SideStore JIT 指南](https://docs.sidestore.io/docs/advanced/jit/) 配对后，在 SideStore 里选择 **Enable JIT**。 |
| 17.0.1–17.3.1 | 用开发签名安装，由电脑上的 [SideJITServer](https://github.com/nythepegasus/SideJITServer) 启用 JIT。也可以通过 [LiveContainer](https://livecontainer.github.io/docs/guides/jit-support/) 调用该服务。 |

如果[发布页](https://github.com/hitode-project/hitode/releases/latest)提供 `Hitode-<版本号>-ios-trollstore.ipa`，下载这个包。也可以按[构建文档](building.md#ios-launcher)在本地构建。该路径无需给 Hitode 导入配对文件，也无需本地回环 VPN。

## 安装（iOS / iPadOS 17.4 及以上）

下文的自签流程需要一台电脑（Mac 或 Windows）、一个 Apple ID 和一根数据线（只在首次连接时用）。第一次大约需要 20 分钟，之后每周花约 1 分钟续签。

> **必须用开发签名安装，推荐使用自己的 Apple ID 自签。**
> 免费 Apple ID（下述方法）或个人付费开发者账号均可。ad-hoc、企业签、"超级签"、TestFlight 等分发签名无法开启 JIT，游戏无法正常游玩。市面上购买的共享开发证书（通配符证书）搭配全能签等工具虽然可能开启 JIT，但有可能出现文件访问异常、扩展或内存扩展失效以及随时掉签的问题，不建议使用。

<details>
<summary>为什么必须用开发签名？为什么不推荐共享证书？</summary>

- **为什么必须用开发签名**：JIT 需要调试器临时附加到 Hitode 上。在自签路径中，由开发签名提供调试权限（`get-task-allow`），各类分发签名都没有这项权限。
- **为什么不推荐购买的共享证书**：这类证书虽然有一部分属于开发签名、可以开启 JIT，但大多使用通配符描述文件（Wildcard Profile），配合全能签等工具重签或修改包名时，容易导致“文件”app 无法正常授权外部游戏目录（见[下文](#点打开没有反应或无法访问游戏文件夹)），也可能缺少内存扩展或破坏内置 JIT 扩展。此外，共享证书和企业证书一样随时可能被苹果吊销，掉签后需要彻底卸载重装，Hitode 不针对这类第三方签名工具提供支持。

</details>

### 选择安装方式

三种方式都先用电脑上的 iloader 装好 LiveContainer + SideStore，开启 JIT 的原理也一样，区别在 Hitode 装在哪里、由谁开启 JIT。

**一般选方式一**：只占 1 个 app 名额，不占 App ID，打开 Hitode 就自动开启 JIT。方式一用不了时，再选方式二或方式三。

| | 方式一（推荐）：装进 LiveContainer，Hitode 自己开启 JIT | 方式二：装进 LiveContainer，用 StikDebug 开启 JIT | 方式三：Hitode 直接安装 |
|---|---|---|---|
| 占用的 app 名额（免费账号共 3 个） | 1 个：LiveContainer + SideStore | 2 个：LiveContainer + SideStore、StikDebug | 2 个：LiveContainer + SideStore、Hitode |
| 另外占用的 App ID（每 7 天最多 10 个） | 不占 | 1 个：StikDebug（Hitode 不占） | 2 个：Hitode 本体和 JIT 扩展 |
| 开启 JIT | 打开 Hitode 时自动开启 | 从 LiveContainer 启动 Hitode 时，由 StikDebug 自动开启 | 打开 Hitode 时自动开启 |
| 配对文件放在 | Hitode | StikDebug | Hitode |
| 续签 | SideStore 续签 LiveContainer，Hitode 不用单独续签 | SideStore 续签 LiveContainer 和 StikDebug，Hitode 不用单独续签 | SideStore 续签 Hitode |
| 要求 | 在 iloader 里安装“LiveContainer + SideStore（每夜构建版）”，需要 2026-11-08 的构建（LiveContainer 3.8.13，提交 9d6ea09b）及以后 | 同样推荐“LiveContainer + SideStore（每夜构建版）”（含 iOS 27 修复与新版内置 SideStore） | 需用内置 SideStore 续签时也推荐每夜构建版 |

### 安装步骤

1. **在手机上下载 Hitode 的 IPA 安装包**，保存到"文件"app 里。
   在 [最新版本的发布页](https://github.com/hitode-project/hitode/releases/latest) 下载 `Hitode-<版本号>-ios.ipa`。选方式二的话，再从 [StikDebug 的发布页](https://github.com/StikDebug/StikDebug/releases/latest) 下载它的 IPA。
2. **在电脑上安装 iloader 2.4.1 或更新版本。** 下载和使用方法见 [iloader 的说明页](https://github.com/nab138/iloader)。
   从 2.4.1 起，iloader 安装的 app 默认开启内存扩展。没有它，游戏可能因为地址空间不足而无法启动。
3. **用数据线连接手机，在 iloader 里登录 Apple ID。**
   手机上会弹出"要信任此电脑吗？"，选择"信任"。信任只能通过数据线完成；之后只要手机和电脑连着同一个 Wi-Fi，下文用到 iloader 的步骤都可以无线进行，iloader 会自动识别设备。
4. **用 iloader 安装 LiveContainer + SideStore**，完成后桌面上会出现 LiveContainer 的图标。
   推荐选择“LiveContainer + SideStore（每夜构建版）”。方式一**必须**使用每夜构建版，它带有 Hitode 自己开启 JIT 所需的“启用应用辅助进程”（从 2026-11-08 的构建，即 LiveContainer 3.8.13 提交 [9d6ea09b](https://github.com/LiveContainer/LiveContainer/commit/9d6ea09b05afa2c8fc537c372795a294db631311) 开始提供，之前装过的旧每夜构建版要重新安装一次）。方式二（以及需要用到内置 SideStore 的方式三）也推荐选每夜构建版：它包含后续对 iOS 27 的兼容性修复，并且内置的 SideStore 0.7.0 带有应对当前登录问题的配置项，而稳定版中没有这些选项。iloader 每次安装的都是最新的每夜构建；用 iloader 2.4.1 之前的版本装过 LiveContainer 的话，也要重新安装一次，才能开启内存扩展。
5. **打开开发者模式。**
   到 设置 → 隐私与安全性 → 开发者模式，打开开关，然后按提示重启手机。不打开的话，自签的 app 都无法启动。详见 [Apple 的说明](https://developer.apple.com/documentation/xcode/enabling-developer-mode-on-a-device)。
6. **信任开发者。**
   第一次打开 LiveContainer 时如果提示"不受信任的开发者"，就到 设置 → 通用 → VPN 与设备管理 里，信任你的 Apple ID。之后用同一个 Apple ID 安装的 app 不用再信任。详见 [Apple 的说明](https://support.apple.com/zh-cn/118254)。
7. **安装 Hitode**，按你选的方式：
   - **方式一**：在 LiveContainer 里点"+"，选中第 1 步下载的 Hitode IPA。装好后长按 Hitode → 设置，打开"启用应用辅助进程"，"带JIT启动"保持关闭，再在"修复"一栏打开"使用 LiveContainer 的包名"。不需要安装 StikDebug。

     <img src="images/ios/livecontainer-helper-process.png" alt="LiveContainer 中 Hitode 的设置：“启用应用辅助进程”已打开，“带 JIT 启动”关闭，修复一栏里的“使用 LiveContainer 的包名”已打开" width="320">
   - **方式二**：在 LiveContainer 里点"+"，选中第 1 步下载的 Hitode IPA。装好后长按 Hitode → 设置，打开"带JIT启动"，并在"修复"一栏打开"使用 LiveContainer 的包名"。然后打开 SideStore，登录同一个 Apple ID，在"My Apps"里点"+"，选中 StikDebug 的 IPA。装好后回到 LiveContainer，在底部的"设置"页把"JIT启用工具"选为"StikDebug"。

     <img src="images/ios/livecontainer-bundle-id.png" alt="LiveContainer 中 Hitode 的设置：“带JIT启动”和修复一栏里的“使用 LiveContainer 的包名”都已打开" width="320">

     <img src="images/ios/livecontainer-jit-enabler.png" alt="LiveContainer 底部“设置”页的 JIT 一栏：“JIT启用工具”选为 StikDebug" width="320">
   - **方式三**：打开 SideStore，登录同一个 Apple ID，在"My Apps"里点"+"，选中 Hitode 的 IPA。完成后，桌面上会出现 Hitode 的图标。如果打开 Hitode 后提示“未开启内存扩展”，就改用 iloader 的“导入 IPA”安装 Hitode。

   第一次用 SideStore 安装或续签前，先按下文“一次性设置”第 1 步连好回环 VPN。SideStore 的具体操作见 [SideStore 文档](https://docs.sidestore.io/)。方式二、方式三要通过 SideStore 安装一次，因为 SideStore 只能续签经它安装的 app。
   由于近期 Apple 改变了认证方式，SideStore 登录可能出现报错。如果暂时登录不上，见下方 [SideStore 登录失败或续签出错](#sidestore-登录失败或续签出错)：方式三（以及方式二的 StikDebug）可以先用电脑上 iloader 的“导入 IPA”安装并续签；等 SideStore 能登录了，再在 SideStore 里安装一次交给它续签。

<details>
<summary>免费 Apple ID 有哪些限制？</summary>

- 签名 7 天后过期，过期前需要续签（见"每次游玩"）。
- 同时最多装 3 个自签 app，每 7 天最多注册 10 个 App ID。
- 直接安装的 Hitode 自带一个 JIT 扩展，扩展需要额外占用 App ID，共计占用 2 个 App ID，但只算 1 个 app 名额。装进 LiveContainer 的 Hitode 不占用 App ID 和名额。

</details>

## 一次性设置

这一节只需要做一次。

### 1. 准备本地回环 VPN

**推荐从 App Store 安装官方 [WireGuard](https://apps.apple.com/app/wireguard/id1441195209)**。它不占免费 Apple ID 的自签名额。方式一（LiveContainer）和方式三（直接安装）都能从 Hitode 设置里导出配置。Hitode 只让发往 `10.7.0.1` 的连接绕回本机，不需要外部 VPN 服务器。

- **用 SideStore 安装或续签时**，请先按 [SideStore 安装指南](https://docs.sidestore.io/docs/installation/prerequisites) 将 SideStore 的配置导入 WireGuard，打开 **SideStore** 隧道。在 [SideStore 0.7.0](https://docs.sidestore.io/docs/installation/install) 的 Settings → User Customizations 中打开 **EMProxy (WireGuard) Server**，按提示重启 SideStore。
- **用 Hitode 自己开启 JIT 时**，切换到 **Hitode** 隧道（第 4 步导出）。两条隧道各用各的密钥和端口，不能混用。Hitode 的回环服务只在启用 JIT 期间运行。
- **想用同一条隧道兼顾续签和 JIT**，可以在 Clash Mi 导入 [`loopback.yaml` 回环配置](https://iamgasgass.github.io/iLoaderX/loopback.html)并连接。已有 Stash、Egern 等工具的用户，也可以使用支持将 `10.7.0.1` 回环到本机的配置。这样就不用导入 WireGuard 配置或开启 EMProxy。方式二由 StikDebug 启用 JIT，请使用这类独立回环 VPN。
- 下架前已经安装 LocalDevVPN 的用户可以继续使用。建议在“设置 → App → App Store”中关闭“卸载未使用的 App”，避免系统自动卸载。

### 2. 配置 LiveContainer 免 JIT 模式（方式一、方式二）

LiveContainer 需要签名证书才能启动里面安装的 app（方式一关闭了“带 JIT 启动”，且 iOS 26 及以上所有方式都强制要求免 JIT 模式）。用 iloader 安装“LiveContainer + SideStore”后，证书在内置的 SideStore 里，需要手动导入到 LiveContainer：

1. 打开 LiveContainer，点“应用”页左上角的 SideStore 图标打开内置 SideStore，到它的“设置”里登录同一个 Apple ID。
2. 确认已连接 SideStore 隧道或独立的本地回环 VPN，在 SideStore 的“My Apps”页点一次“Refresh All”。
3. 退出 SideStore，回到 LiveContainer 底部的“设置”页，在“免JIT模式”一栏点“从SideStore导入证书”并确认。
4. “导入证书”按钮变成“移除证书”就说明导入成功；也可以点“免JIT模式诊断”确认配置正常。详见 [LiveContainer + SideStore 文档](https://livecontainer.github.io/docs/installation/lc_sidestore)。

如果第 1 步登录内置 SideStore 报错（如 HTTP 503、`unparseable format`、`-45063`），请直接查看下方 [SideStore 登录失败或续签出错](#sidestore-登录失败或续签出错) 里的对应 issue 进展，或先改用方式三由电脑上的 iloader 直接安装 Hitode。

### 3. 放好配对文件

开启 JIT 需要一个配对文件 `pairingFile.plist`，这个文件要用 iloader 在你自己的电脑上生成。

**方式一、方式三**：把配对文件放进 Hitode。

1. 在 iloader 里选择“管理配对文件”导出配对文件，保存为 `pairingFile.plist`。
2. 把它传到手机上，下面任选一种方法。方式一的 Hitode 装在 LiveContainer 里，"访达"和 Apple Devices 里看不到它，请用局域网的方法。
   - **数据线（Mac，方式三）**：打开"访达"，在侧边栏选中你的 iPhone，进入"文件"标签页，把 `pairingFile.plist` 拖到 Hitode 上。详见 [Apple 的说明](https://support.apple.com/zh-cn/119585)。这种方法传完就直接放好了，不用再导入。
   - **数据线（Windows，方式三）**：用 Apple Devices 或 iTunes 的文件共享。
   - **局域网**：用 [LocalSend](https://localsend.org/) 从电脑发到手机。Mac 用户也可以用隔空投送。然后在 Hitode 设置里点"导入配对文件"，到"文件"app 里选中刚收到的文件。导入完成后，把收到的那份删掉。
3. 打开 Hitode 的设置页，看到"配对文件已导入"就说明成功了。

![在"访达"的"文件"标签页里，pairingFile.plist 已放进 Hitode 文件夹](images/ios/finder-file-sharing.png)

如果手机上已经有配对文件（比如 iloader 给 StikDebug 放过一份），也可以在 Hitode 设置里点"导入配对文件"，到"文件"app 里选中它。

**方式二**：在 iloader 里选择"管理配对文件"，把配对文件放进 StikDebug。Hitode 不需要配对文件。

> **配对文件要像密码一样保管。**
> 拿到这个文件的人，就能像你信任过的电脑一样访问你的手机，比如安装或删除 app、读取 app 里的数据。
> - 只在自己的电脑上生成，不要用别人发来的，也不要用网上的"在线生成"服务。
> - 只在自己的设备之间直接传输：数据线、信任的私有 Wi-Fi 下的 LocalSend 或隔空投送都可以。不要在公共 Wi-Fi 下传输，接收时确认发送方是你自己的电脑。
> - 不要通过 SNS 软件或网盘发送给其他人，提交反馈时也不要附上它。
> - 不要把 Hitode 的整个文件夹分享给别人，配对文件就在里面。
> - 如果怀疑泄露了：到 设置 → 通用 → 传输或还原 iPhone → 还原 → 还原位置与隐私，这会清除所有受信任的电脑，已有的配对文件全部失效，重新信任后也不会恢复。然后插线重新信任电脑，用 iloader 生成新的配对文件，重新放进 Hitode 和 SideStore。注意这也会重置所有 app 的位置、照片等权限。

### 4. 开启 JIT

**方式一、方式三**：

1. 打开 Hitode（方式一从 LiveContainer 里打开），进入“设置 → JIT 加速”。可以先点“下载”获取开发者镜像（约 16 MB）。如果你用的是独立回环 VPN，直接连接它，跳到第 3 步。
2. 点**导出 WireGuard 配置**，在分享面板中选择 WireGuard，导入 `Hitode.conf`。如果找不到 WireGuard，选“存储到‘文件’”，再到 WireGuard 点“+”从文件导入。按提示允许添加 VPN 配置，打开 **Hitode** 隧道。配置里有私钥，请勿发给他人，导入后删除另存的副本。
3. 回到 Hitode，等待自动启用，或点“启用 JIT”。如果系统询问是否允许访问本地网络，请允许。
   若未提前下载开发者镜像，Hitode 会自动下载，然后显示挂载镜像、准备 JIT 代码池等进度。iOS 27 每次重启都会换一个配对端口，重启后第一次开启时可能多显示几秒“正在查找设备的配对端口…”。
4. 进度结束后，设置页的“JIT 加速”显示“已启用”。未启用时的 JIT 提示默认开启，可在游戏库顶部横幅点“不再提醒”关闭，也可在设置页的“JIT 提示”随时开关，同时控制游戏库横幅和启动游戏前的 JIT 提醒。

“打开启动器时自动启用 JIT”默认开启。已启用 JIT 时，仍可在“本地回环 VPN”一行导出配置。导出会沿用原来的密钥。如果端口被占用，或者上次的端口冲突尚未解决，重新导出会自动换用空闲端口。删除 Hitode 或 LiveContainer 中的应用数据后，需要重新导出并替换 WireGuard 里的旧隧道。

<img src="images/ios/settings-jit.png" alt="Hitode 设置页：JIT 加速显示已启用" width="320">

**方式二**：

1. 连接支持 StikDebug 的独立本地回环 VPN。
2. 在 LiveContainer 里启动 Hitode。LiveContainer 会先打开 StikDebug 开启 JIT，再打开 Hitode。StikDebug 第一次使用时会自己下载开发者镜像。
3. Hitode 设置页的"JIT 加速"显示"已启用"。以后每次从 LiveContainer 启动 Hitode，都会这样自动开启。

<img src="images/ios/settings-jit-livecontainer.png" alt="LiveContainer 中的 Hitode 设置页：JIT 加速显示已启用" width="320">

## 每次游玩

1. 在 WireGuard 中打开 **Hitode** 隧道，或连接独立的本地回环 VPN（方式二用后者）。
2. 打开 Hitode，等 JIT 开启后再进游戏。方式一、方式二要从 LiveContainer 启动 Hitode。
   JIT 开启之前就启动的游戏，这一整局都会以解释模式运行，速度慢很多。
3. JIT 显示“已启用”后就可以断开本地回环 VPN，切回平时用的 VPN。

### 每 7 天续签一次

免费 Apple ID 签的 app 7 天后过期，过期后就无法打开。建议每隔几天手动续签或搭配快捷指令自动化续签：

- **平时**：在 WireGuard 切到 **SideStore** 隧道，打开 SideStore 刷新，下次玩之前再切回 **Hitode**。使用 Clash Mi 等独立回环 VPN 时无需切换。方式一刷新 LiveContainer，方式二刷新 LiveContainer 和 StikDebug，方式三刷新 Hitode。具体操作见 [SideStore 文档](https://docs.sidestore.io/)。
- **SideStore 登录失败或已经过期时**：用电脑上的 iloader 重新安装一次。

续签和重新安装时，**请一直使用同一个 Apple ID**。这样新安装的 app 会直接覆盖旧的，游戏和存档都会保留。方式一、方式二更新 Hitode 时，在 LiveContainer 里重新导入新版 IPA 即可。

<details>
<summary>换了 Apple ID 会怎么样？（方式三）</summary>

签名工具会把 Apple ID 对应的开发者编号加到 app 的标识里，所以换一个 Apple ID 签名，系统会把它当成另一个 app：

- 桌面上会多出一个新的 Hitode，里面是空的。旧的 Hitode 还在，但到期后就打不开了。
- 写在游戏文件夹里的存档跟着游戏走，不受影响。写在 C 盘的存档留在旧 Hitode 里，换之前先在"文件"app 里把旧 Hitode 文件夹里的"C"文件夹复制到新 Hitode 的文件夹里。游戏设置等写在注册表里的内容不会带过去。
- 游戏放在 Hitode 文件夹之外的话（推荐的做法），在新 Hitode 里重新"添加游戏文件夹"即可。
- 配对文件只和设备有关，换 Apple ID 后照样能用，把它从旧 Hitode 的文件夹移到新 Hitode 的文件夹里就行。

</details>

## 导入游戏

Hitode 默认直接在原来的位置读取游戏文件夹，不会复制一份。

在 LiveContainer 中使用时，请先返回 LiveContainer，长按 Hitode → 设置，打开“使用 LiveContainer 的包名”，再重新启动 Hitode。导入确认页仅在首次导入时显示这条提示；未开启时，可能在“文件”里选好文件夹、点“打开”后没有反应。

> **把游戏放在 Hitode 文件夹之外。**
> 建议在"文件"app 的"我的 iPhone"下新建一个文件夹（比如"Games"），专门存放游戏。放在 Hitode 自己的文件夹里的游戏，会在删除 Hitode 时被一起删掉，换 Apple ID 重新安装时也要手动搬家。

1. 用任意你喜欢的方式把游戏文件夹传到手机上，再在"文件"app 里移到你建的游戏文件夹

2. 在 Hitode 里点"添加游戏文件夹"，在"文件"里选中**整个游戏文件夹**，不要只选里面的程序。

存档分两种，取决于游戏把它写在哪里：

- **写在游戏文件夹里**：Hitode 直接写回原来的游戏文件夹。游戏放在 Hitode 文件夹之外时，删除 Hitode 也不会丢。
- **写在 C 盘**（比如"我的文档"、AppData 等 Windows 用户目录）：放在 Hitode 文件夹里的"C"文件夹中，**删除 Hitode 时会一起消失**。在游戏的管理菜单或游戏设置里点"打开 C 盘"可以看到它，删除 Hitode 之前请把里面的存档复制到别处保存。

游戏设置等写在注册表里的内容保存在 Hitode 的私有数据里，删除 Hitode 时同样会消失。

## 常见问题

下面的小标题就是 Hitode 里显示的提示文字。

### 点“打开”没有反应，或无法访问游戏文件夹

用共享开发证书等非标准方式签名时，如果签名工具改过包名，系统可能不允许 Hitode 读取“文件”里的文件夹，点“打开”也没有反应。Hitode 发现包名与签名不一致，或没能选到文件夹时，会提示改为复制，点“复制后导入”即可。也可以自己在设置的“存储”里打开“导入时复制游戏文件夹”。

之后在“文件”里**进入游戏文件夹**，点“打开”，系统会把整个文件夹复制到 Hitode 里，游戏从副本运行。

副本会额外占用空间，可以在“管理游戏存储”里查看和删除。存档也写在副本里，**删除 Hitode 或副本时会一起消失**，原来的文件夹不会改变。之前添加过、现在打不开的游戏，点“重新定位…”或“重新选择文件夹…”再选一次即可。

### 未开启内存扩展

当前安装没有内存扩展，游戏可能因为地址空间不足而无法启动。请用 iloader 2.4.1 或更新版本重新安装：装在 LiveContainer 里的 Hitode 用的是 LiveContainer 的签名，要重新安装 LiveContainer（见"安装"第 4 步），Hitode 本身不用重装；直接安装的 Hitode 用 iloader 的“导入 IPA”重新安装。

### 设备的地址空间不足，游戏无法启动

如果 Hitode 同时提示“未开启内存扩展”，按上一条重新安装即可。已经开启了内存扩展还出现这条提示的话，重新打开 Hitode 也无法解决，请在游戏菜单里选“报告问题…”提交报告。报告会附上排查需要的地址空间信息。

### 当前签名不支持 JIT

你装的是分发签名的 Hitode，比如 ad-hoc、企业签或 TestFlight。请删掉它，按"安装"一节用开发签名重新安装。注意写在 C 盘的存档会一起删除，删除前先按"导入游戏"一节把它们复制出来。

### 本地 WireGuard 端口可能已被占用。请点“导出 WireGuard 配置”更换端口，在 WireGuard 中删除旧的 Hitode 隧道，再导入新的 Hitode.conf

Hitode 无法使用原来的本地 UDP 端口，也没能通过其他回环 VPN 连接设备。在“设置 → JIT 加速”点“导出 WireGuard 配置”。即使占用端口的应用已经退出或 Hitode 已重启，这次导出也会换用空闲端口。请在 WireGuard 中删除旧的 **Hitode** 隧道，按“一次性设置”第 4 步导入新的 `Hitode.conf` 并连接。无需重新配对。使用其他回环 VPN 时，检查它能否把 `10.7.0.1` 的连接送回本机即可。

### 无法连接 10.7.0.1，请检查本地回环 VPN 是否已连接

确认 WireGuard 选中的是 **Hitode** 隧道，断开后重新连接，再回到 Hitode 重试。删除重装过 Hitode 的话，按“一次性设置”第 4 步重新导出配置。使用其他 VPN 时，确认它能把 `10.7.0.1` 的连接送回本机，并且没有被别的 VPN 替换。

### 设备上找不到配对服务，请确认已开启开发者模式，重新连接本地回环 VPN 后再试

设备可以连接，但配对服务没有应答。确认“设置 → 隐私与安全性 → 开发者模式”已打开，重新连接本地回环 VPN，然后回到 Hitode 重试。仍然不行就重启手机。

### 这台设备不接受当前的配对文件，请用 iloader 重新生成 pairingFile.plist 并重新导入

这份配对文件已经失效，或者不是这台设备的，比如还原过位置与隐私，或者放错了别的设备的文件。请按“一次性设置”第 3 步，用 iloader 为这台设备重新生成 `pairingFile.plist`，再导入 Hitode。

### LiveContainer 提示需要配置免 JIT 模式（JITLess mode is required）

方式一在任何系统上、以及方式二在 iOS 26 及以上系统上，都必须先给 LiveContainer 导入签名证书，否则启动 Hitode 时会在进入应用前直接报错退出（此时打开 LiveContainer 的数据文件夹也只会看到一个 `LCContainerInfo.plist`，不会生成 `Documents`、`Library` 等子文件夹）。

请按“一次性设置”第 2 步完成证书导入。如果已经登录内置 SideStore，点“从SideStore导入证书”时仍提示“证书未找到，你是否登录了内置SideStore？”，可在内置 SideStore 的“设置”底部点“Export Signing Certificate...”导出证书并设置一个密码，再回到 LiveContainer 的“设置 → 免JIT模式”点“导入证书”选中导出的文件。

### LiveContainer 无法启动 Hitode 的 JIT 扩展

LiveContainer 版本太旧，或者没有打开"启用应用辅助进程"。请按"安装"第 4 步，在 iloader 里重新安装“LiveContainer + SideStore（每夜构建版）”，然后长按 Hitode → 设置，打开"启用应用辅助进程"，再重新启动 Hitode。也可以按方式二改用 StikDebug 开启 JIT。

### 这是 SideStore 等使用的旧格式配对文件，请选择 StikDebug 使用的 pairingFile.plist

你选中的是 SideStore 用的另一种配对文件。请按“一次性设置”第 3 步，用 iloader 导出 `pairingFile.plist`。

### 这不是配对文件，请选择 StikDebug 使用的 pairingFile.plist

你选中的文件不是配对文件，请重新选择。

### SideStore 登录失败或续签出错

比如提示 `503 Service Temporarily Unavailable`、`Invalid server response: unparseable format`、`ADI native error -45063`、`-80045`、`"Failed to Sign In"` 或“数据格式错误”。这是 SideStore 和 Apple 认证接口之间的问题，和 Hitode 无关。遇到这类报错时不要盲目反复重试，也不要点 SideStore 的“撤销证书（Revoke）”，以免影响已安装的其他自签 app。

- **查看对应报错的追踪 issue 与临时办法**（SideStore 官方发新版修复前可先参考评论区讨论）：
  - 提示 **503** 或 **`unparseable format`**：见 [SideStore/SideStore#1745](https://github.com/SideStore/SideStore/issues/1745)。
  - 提示 **`ADI native error -45063`**：见 [SideStore/SideStore#1765](https://github.com/SideStore/SideStore/issues/1765)（与 `#1745` 关联）。
  - **注意**：上述 issue 里用到的临时设置项（如 `User Customizations`、`Anisette Client Configuration`）仅 **SideStore 每夜构建版（0.7.0）** 提供，稳定版里没有这些选项。如果之前装的是“LiveContainer + SideStore（稳定版）”，需先在电脑上用 iloader 改装“LiveContainer + SideStore（每夜构建版）”（使用同一个 Apple ID 覆盖安装即可，会保留原有数据），再按 issue 中的方法调整。
  - 其他登录或续签问题，见 [SideStore 文档](https://docs.sidestore.io/) 和 [SideStore GitHub issues](https://github.com/SideStore/SideStore/issues)。
- **不想折腾临时办法时的替代方案**：
  - **方式一、方式二**：LiveContainer 需要登录内置 SideStore 来导入免 JIT 证书；若暂时登不上，可以先改用**方式三**——把 Hitode 的 IPA 下载到电脑，用 iloader 的“导入 IPA”直接安装到手机（不依赖 SideStore，7 天后也用 iloader 续签），等 SideStore 官方修复后再切回 LiveContainer。
  - **方式三**（以及方式二的 StikDebug）：直接用电脑上的 iloader“导入 IPA”安装和续签即可；等 SideStore 恢复后，再在 SideStore 里安装一次交给它续签。

### 游戏能运行但很卡

在设置页确认“JIT 加速”是否显示“已启用”，未启用时按“一次性设置”第 4 步操作。还要注意：JIT 开启之前就启动的游戏，要退出后重新启动才会用上 JIT。

## 参考链接

- [iloader](https://github.com/nab138/iloader)：电脑端安装工具，也用来生成配对文件。
- [SideStore 文档](https://docs.sidestore.io/)：手机端续签工具。
- [LiveContainer](https://github.com/LiveContainer/LiveContainer)：不占 App ID 运行自签 app 的容器。
- [StikDebug](https://github.com/StikDebug/StikDebug)：方式二用来开启 JIT。
- [WireGuard](https://apps.apple.com/app/wireguard/id1441195209)：导入 Hitode 或 SideStore 的本地回环配置。
- [LocalSend](https://localsend.org/)：局域网传文件，用来传配对文件和游戏。
- [Apple：信任开发者](https://support.apple.com/zh-cn/118254)
- [Apple：打开开发者模式](https://developer.apple.com/documentation/xcode/enabling-developer-mode-on-a-device)
- [Apple：使用"访达"共享文件](https://support.apple.com/zh-cn/119585)
