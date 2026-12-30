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
  return check.machine === "x86" && [932, 936, 950].includes(check.codepage);
}

export function assessment(check: Readiness): string {
  if (check.machine === "x64" || check.opengl) return "建议在 Windows 游玩";
  if (!supported(check)) return "兼容性未知";
  if (check.disc || check.registry) return "可能需要额外设置";
  return "可尝试跨端游玩";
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
