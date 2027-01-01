import { call, isAclError } from "./bridge";
import { device } from "./device.svelte";
import { t } from "./i18n.svelte";
import { prefs } from "./prefs.svelte";

/** Observed iOS code-pool status, authoritative allocator snapshot fields, and failure kind (IOS-JIT-1, IOS-JIT-2). */
export interface CodePoolDiagnostics {
  status: "pending" | "ready" | "failed";
  preparedMib: number | null;
  adaptiveCapMib: number | null;
  vaCapMib: number | null;
  txmCapMib: number | null;
  availableMemoryMib: number | null;
  jumboVa: boolean | null;
  txmMode: boolean | null;
  requestedMib: number | null;
  failureKind: string | null;
}

/** iOS: whether games run translated to native code (IOS-JIT-1, IOS-JIT-2). */
export interface JitStatus {
  ready: boolean;
  debuggable: boolean;
  /** The signature raises the memory limit and address space (IOS-MEM-4). */
  increasedMemoryLimit: boolean;
  error: string | null;
  waiting: boolean;
  task: "enable" | "ddiStatus" | "downloadDdi" | null;
  liveContainer: boolean;
  externalOnly: boolean;
  pairingFile: boolean;
  stage: string | null;
  /** Whether the developer disk image is downloaded; null until checked. */
  ddi: boolean | null;
  codePool?: CodePoolDiagnostics;
}

const errors: Record<string, string> = {
  jitSigningUnsupported: "此安装未获得调试权限，请使用支持 JIT 的开发签名重新签名安装。",
  jitExternalRequired: "请用当前系统支持的外部工具启用 JIT：TrollStore、SideStore 或电脑端 SideJITServer。",
  invalidPairing: "这不是配对文件，请选择 StikDebug 使用的 pairingFile.plist",
  lockdownPairing: "这是 SideStore 等使用的旧格式配对文件，请选择 StikDebug 使用的 pairingFile.plist",
  memoryLimitMissing: "当前安装没有内存扩展，游戏可能因地址空间不足无法启动。请用 iloader 2.4.1 或更新版本重新安装 Hitode；装在 LiveContainer 里的话，重新安装 LiveContainer。",
  noGuestWindow: "设备的地址空间不足，游戏无法启动。请用 iloader 2.4.1 或更新版本重新安装 Hitode；装在 LiveContainer 里的话，重新安装 LiveContainer。",
  noGuestWindowExtended: "设备的地址空间不足，游戏无法启动，重新打开 Hitode 也无法解决。请在游戏菜单里选“报告问题…”提交报告，报告会附上排查需要的地址空间信息。",
  jitLiveContainerHelper: "LiveContainer 无法启动 Hitode 的 JIT 扩展。请用 iloader 重新安装“LiveContainer + SideStore（每夜构建版）”，长按 Hitode → 设置，打开“启用应用辅助进程”后重新启动 Hitode。",
};

const stages: Record<string, string> = {
  starting: "正在启动 JIT 助手…",
  connecting: "正在连接设备，请保持本地回环 VPN 开启…",
  scanning: "正在查找设备的配对端口…",
  checkingDdi: "正在检查开发者镜像…",
  downloading: "正在下载开发者镜像…",
  mounting: "正在挂载开发者镜像…",
  attaching: "正在连接调试器…",
  preparing: "正在准备 JIT 代码池…",
};

/** A host error, or a code the helper answers, in the user's words. */
export function explainJit(error: string): string {
  if (error.startsWith("WireGuard loopback port ")) return t("本地 WireGuard 端口可能已被占用。请点“导出 WireGuard 配置”更换端口，在 WireGuard 中删除旧的 Hitode 隧道，再导入新的 Hitode.conf");
  if (error.startsWith("10.7.0.1 unreachable")) return t("无法连接 10.7.0.1，请检查本地回环 VPN 是否已连接");
  if (error.startsWith("no RemotePairing service found")) return t("设备上找不到配对服务，请确认已开启开发者模式，重新连接本地回环 VPN 后再试");
  if (error.includes("Pair verify failed")) return t("这台设备不接受当前的配对文件，请用 iloader 重新生成 pairingFile.plist 并重新导入");
  return errors[error] ? t(errors[error]) : error;
}

/**
 * The JIT state the library, the launch screen and settings share. A game
 * started without JIT runs interpreted for its whole run, so a configured
 * launcher asks for JIT as soon as it opens, and again when it returns to the
 * foreground after a failed attempt (the user may just have turned on
 * the local loopback VPN).
 */
class Jit {
  status = $state<JitStatus | null>(null);
  /** The last command error, shown until the next request. */
  requestError = $state("");
  exporting = $state(false);
  #ddiAsked = false;
  #autoTried = false;
  #timer: ReturnType<typeof setInterval> | null = null;

  /** Only the iOS player has this row; elsewhere the store stays empty. */
  readonly active = $derived(device.platform === "ios" && device.gameView);
  /** A helper request is running; background status checks do not count. */
  readonly busy = $derived(!!this.status?.waiting && this.status.task !== "ddiStatus");
  /** The installation lacks the memory extension, so games may not fit. */
  readonly memoryMissing = $derived(!!this.status && !this.status.increasedMemoryLimit);
  readonly signingUnsupported = $derived(!!this.status && !this.status.ready && !this.status.debuggable);
  /** The host can use the embedded helper and has a pairing file. */
  readonly configured = $derived(!!this.status && this.status.debuggable && this.status.pairingFile && !this.status.externalOnly);

  /** What the row and the banner say about the current state. */
  readonly note = $derived.by(() => {
    const status = this.status;
    if (!status) return "";
    if (status.ready) return t("已启用");
    if (!status.debuggable) return explainJit("jitSigningUnsupported");
    if (status.externalOnly && !status.error) return explainJit("jitExternalRequired");
    if (this.requestError) return this.requestError;
    if (this.busy) return t(stages[status.stage ?? "starting"] ?? "正在启动 JIT 助手…");
    if (status.error) return explainJit(status.error);
    return t("未启用");
  });

  /** Starts polling once the host says this is the iOS player. */
  start(): void {
    if (this.#timer) return;
    void this.refresh();
    this.#timer = setInterval(() => {
      if (!this.status?.ready) void this.refresh();
    }, 1000);
    document.addEventListener("visibilitychange", () => {
      if (document.visibilityState === "visible") void this.#retryAfterReturn();
    });
  }

  async refresh(): Promise<void> {
    this.status = await call<JitStatus | null>("jit_status", {}, null).catch(() => null);
    const status = this.status;
    if (!status || status.ready || !status.debuggable || status.externalOnly) return;
    if (status.waiting) return;
    // Enabling checks the image itself, so it goes first.
    if (prefs.autoJit && status.pairingFile && !this.#autoTried) {
      this.#autoTried = true;
      void this.enable();
      return;
    }
    // Ask the helper once per run; the answer stays in the host afterwards.
    if (status.ddi === null && !this.#ddiAsked) {
      this.#ddiAsked = true;
      void call("check_ddi", {}, null).catch((error) => {
        if (isAclError(error)) this.#ddiAsked = false;
      });
    }
  }

  async #retryAfterReturn(): Promise<void> {
    await this.refresh();
    const status = this.status;
    if (prefs.autoJit && this.configured && status && !status.ready && !status.waiting && status.error) void this.enable();
  }

  enable(): Promise<void> {
    return this.#run("request_jit");
  }

  downloadDdi(): Promise<void> {
    return this.#run("download_ddi");
  }

  async exportWireGuard(): Promise<void> {
    if (this.exporting) return;
    this.exporting = true;
    try {
      await this.#run("export_wireguard_config");
    } finally {
      this.exporting = false;
    }
  }

  async importPairing(): Promise<void> {
    this.requestError = "";
    try {
      const imported = await call<boolean>("import_pairing_file", {}, false);
      await this.refresh();
      // A newly configured launcher enables JIT at once, as it would at launch.
      if (imported && prefs.autoJit && this.configured && this.status && !this.status.ready && !this.status.waiting) void this.enable();
    } catch (error) {
      this.requestError = explainJit(String(error));
    }
  }

  async #run(command: string, args: Record<string, unknown> = {}): Promise<void> {
    this.requestError = "";
    try {
      await call(command, args, null);
      await this.refresh();
    } catch (error) {
      this.requestError = explainJit(String(error));
    }
  }

  /** Resolves once a running request ends; at once when none runs. */
  async settled(): Promise<void> {
    while (this.status?.waiting && this.status.task !== "ddiStatus") {
      await new Promise((resolve) => setTimeout(resolve, 300));
      await this.refresh();
    }
  }
}

export const jit = new Jit();
