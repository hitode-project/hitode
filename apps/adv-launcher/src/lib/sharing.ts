export type Access = "browse" | "play" | "download";
export interface Grant {
  gameId: string;
  access: Access;
  offered: boolean;
}

export interface Permissions {
  fullLibrary: boolean;
  excluded: string[];
  grants: Grant[];
}

export function gameAccess(grant: Grant | undefined, inherited: boolean, compatible: boolean) {
  if (!grant) return inherited && compatible ? "download" : "";
  return compatible ? grant.access : "browse";
}

export interface Readiness {
  machine: string;
  codepage: number;
  opengl: boolean;
  disc: boolean;
  registry: boolean;
}

/** Keep static warnings separate from the program and code-page requirements. */
export function supported(check: Readiness): boolean {
  return (check.machine === "x86" || check.machine === "x64") && [932, 936, 950].includes(check.codepage);
}

export function assessment(check: Readiness): string {
  if (check.opengl) return "建议在 Windows 游玩";
  if (!supported(check)) return "兼容性未知";
  if (check.machine === "x64") return "64 位程序（实验性）";
  if (check.disc || check.registry) return "可能需要额外设置";
  return "可尝试跨端游玩";
}

/** What to say about a program that can be shared, or nothing. */
export function advisory(check: Readiness): string {
  const plain = check.machine === "x86" && !check.opengl && !check.disc && !check.registry;
  return supported(check) && !plain ? assessment(check) : "";
}

const SHARE_ERRORS: Record<string, string> = {
  network_hardlink: "硬链接文件暂不支持共享",
  network_missing: "找不到游戏主程序或文件夹",
  network_busy: "文件正被占用，请稍后重试",
  network_denied: "无权访问此游戏目录",
  network_program_unsupported: "此游戏暂不支持跨端运行",
};

/** Explains why a local Windows game cannot be shared for cross-device play. */
export function readinessIssue(check: Readiness | null | undefined, error?: string): string {
  if (error) return SHARE_ERRORS[error] ?? "检查失败，请稍后再试";
  if (!check) return "";
  if (check.machine !== "x86" && check.machine !== "x64") return "主程序无法跨端运行";
  if (![932, 936, 950].includes(check.codepage)) return "暂不支持此文字编码";
  return "";
}

/** Local Windows sharing error key (never reuses remote WebDAV/SMB wording). */
export function shareErrorKey(error: unknown): string | null {
  return SHARE_ERRORS[String(error)] ?? null;
}

export interface SharedGame {
  share: string;
  title: string;
  exe: string;
  edition: string;
  available: boolean;
  access: Access;
  offered: boolean;
  readiness: Readiness;
}

export interface Catalog {
  games: SharedGame[];
  next: number | null;
}

interface Copy {
  edition?: string;
  updating?: boolean;
  kept: boolean;
  offline: boolean;
}

/** Match the server's permissions without treating a newer edition as an update request. */
export function sharedActions(item: SharedGame, copy?: Copy, localExe?: string) {
  const allowed = item.available && item.access !== "browse" && supported(item.readiness);
  const outdated = !!copy && item.available && (copy.edition !== item.edition || !!copy.updating);
  const renamed = outdated && !!localExe && item.exe !== localExe;
  const ready = !!copy && !copy.updating && (copy.offline || (allowed && !outdated));
  return {
    ready,
    add: allowed && !copy,
    renamed,
    update: allowed && outdated && !renamed && (!copy.kept || item.access === "download"),
    download: allowed && !outdated && item.access === "download" && !copy?.offline,
    confirm: allowed && !outdated && item.offered && item.access === "download" && !!copy?.offline,
  };
}

/** A send shortcut opens just one grant list, in the order the player sees. */
export function firstShareReceiver(peers: readonly { platform: string; deviceId: string }[]) {
  return peers.find(peer => peer.platform !== "windows")?.deviceId;
}

/** Prefer pending offers, then reachable PCs. Keep offline PCs discoverable. */
export function pairedComputers<T extends { platform: string; deviceId: string }>(
  peers: T[], presence: Record<string, { online: boolean; offered?: boolean }>,
) {
  const rank = (peer: T) => {
    const state = presence[peer.deviceId];
    return !state?.online ? 2 : state.offered ? 0 : 1;
  };
  return peers.filter(peer => peer.platform === "windows").sort((a, b) => rank(a) - rank(b));
}

/** Each expanded list keeps results until closed. Scrolling drops queued work. */
export class VisibleChecks {
  #pending = new Set<string>();
  #started = new Set<string>();
  #active = 0;
  #inspect: (id: string) => Promise<void>;

  constructor(inspect: (id: string) => Promise<void>) {
    this.#inspect = inspect;
  }

  visible(id: string, visible: boolean) {
    if (!visible) this.#pending.delete(id);
    else if (!this.#started.has(id)) {
      this.#pending.add(id);
      this.#pump();
    }
  }

  #pump() {
    for (const id of this.#pending) {
      if (this.#active >= 2) break;
      this.#pending.delete(id);
      this.#started.add(id);
      this.#active++;
      void this.#inspect(id).finally(() => {
        this.#active--;
        this.#pump();
      });
    }
  }
}
