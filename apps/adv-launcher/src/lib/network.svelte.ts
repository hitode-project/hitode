import { Channel } from "@tauri-apps/api/core";
import { call, invokeHost, onHostEvent, preview } from "./bridge";
import { t } from "./i18n.svelte";

// SMB, WebDAV and paired libraries share the same local store.

export interface Server {
  id: string;
  kind: "smb" | "webdav";
  name: string;
  address: string;
  username: string;
  allowHttp: boolean;
}

export interface ServerChild {
  name: string;
  directory: boolean;
  size: number;
}

export interface NetworkProgress {
  files: number;
  bytes: number;
  total: number;
}

export interface NetworkGame {
  /** The managed copy's id. */
  id: string;
  server: string | null;
  /** Present only on copies from a paired Hitode library. */
  peer?: string;
  share?: string;
  gameId?: string;
  edition?: string;
  updating?: boolean;
  path: string;
  cached: number;
  total: number;
  /** The player asked for the whole game; it stays until it is freed. */
  kept: boolean;
  /** Kept and complete. */
  offline: boolean;
  /** Of each game that runs from this copy. */
  saves: GameSaves[];
}

export interface GameSaves {
  gameId: string;
  sync: boolean;
  /** A code for {@link networkError}: why both sides do not hold the same. */
  trouble: string | null;
  /** All known saves lie outside the game's folder. */
  elsewhere: boolean;
}

/** A game whose saves changed here and on its server. Times are in milliseconds. */
export interface SaveSides {
  /** Names the contents of both sides; the choice is about these. */
  id: string;
  setName: string;
  server: string;
  here: number;
  there: number;
}

export const SAVES_CONFLICT = "network_saves_conflict";
/** Troubles that only another start or another save set ends. */
export const SAVES_WAIT = [SAVES_CONFLICT, "network_saves_other_set"];

export interface Waiting {
  trouble: "offline" | "changed" | "storage" | null;
  detail: string | null;
}

/** A server that announced itself on the local network. */
export interface FoundServer {
  name: string;
  host: string;
}

const MB = 1_048_576;
export const LIMITS = [256, 512, 1024, 2048, 4096, 8192].map((mb) => mb * MB);

const WORDS: Record<string, string> = {
  network_program_unsupported: "跨端游玩和下载需要使用 CP932、CP936 或 CP950 的 x86 程序。仍可共享给对方浏览。",
  network_denied: "服务器拒绝了这个账号，请检查用户名和密码。",
  network_address: "地址不完整或格式不对。WebDAV 地址要以 https:// 开头。",
  network_insecure: "这个地址没有加密。请改用 https://，或打开“允许非 HTTPS 连接”。",
  network_missing: "服务器上找不到这个文件夹。",
  network_changed: "服务器上的游戏文件已更改，请退出游戏后重新开始。",
  network_unsupported: "此文件夹无法流式读取：服务器不支持分段读取，或文件过多。",
  network_busy: "服务器请求过于频繁，请稍后再试。",
  network_unreachable: "无法连接服务器，请检查网络和服务器状态。",
  network_storage: "本机空间不足。",
  network_no_server: "这个游戏的服务器已被移除，请重新添加服务器。",
  network_in_use: "还有游戏在用这个服务器，请先删除这些游戏的本地副本。",
  network_incomplete: "请先全部下载，再复制到其他位置。",
  network_saves_pending: "尚未完成。",
  network_saves_read_only: "服务器上的文件夹为只读。",
  network_ambiguous: "服务器上有仅大小写不同的同名文件。",
  network_file_in_use: "文件正被其他程序使用。",
  network_saves_conflict: "本机和服务器都有更改，启动游戏时可选择。",
  network_saves_other_set: "当前使用的是另一个存档集。",
};

/** Words a host error about a server for the player. */
export function networkError(error: unknown): string {
  const code = String(error);
  const words = WORDS[code];
  return words ? t(words) : code;
}

export function isCancelled(error: unknown): boolean {
  return String(error) === "cancelled";
}

const PREVIEW_CHILDREN: ServerChild[] = [
  { name: "Star Island", directory: true, size: 0 },
  { name: "Rainy Bookshop", directory: true, size: 0 },
  { name: "game.exe", directory: false, size: 3 * MB },
  { name: "data.xp3", directory: false, size: 1800 * MB },
];

class Network {
  servers = $state<Server[]>(preview ? [
    { id: "nas", kind: "smb", name: "NAS", address: "192.168.1.20", username: "player", allowHttp: false },
  ] : []);
  withPassword = $state<string[]>(preview ? ["nas"] : []);
  limit = $state(512 * MB);
  clearAfterPlay = $state(false);
  games = $state<NetworkGame[]>(preview ? [
    { id: "star-island", server: "NAS", path: "games/Star Island", cached: 380 * MB, total: 3482 * MB, kept: false, offline: false,
      saves: [{ gameId: "star-island", sync: true, trouble: null, elsewhere: false }] },
  ] : []);
  /** Set while the running game waits noticeably for its server. */
  waiting = $state<Waiting | null>(null);
  /** The game whose saves stayed here when it ended, until the player has seen it. */
  unsent = $state<string | null>(null);

  constructor() {
    onHostEvent<Waiting | null>("network_waiting", (waiting) => (this.waiting = waiting));
    onHostEvent("game_finished", () => (this.waiting = null));
    onHostEvent<string | null>("network_saves_sent", (unsent) => {
      this.unsent = unsent;
      void this.loadGames().catch(() => {});
    });
    // The launcher sends unsent saves when it starts, which can fail before this page listens.
    void call<string | null>("network_unsent", {}, null).then((unsent) => (this.unsent ??= unsent), () => {});
  }

  async load(): Promise<void> {
    const found = await call<{ servers: Server[]; withPassword: string[]; limit: number; clearAfterPlay: boolean } | null>("network_servers", {}, null);
    if (!found) return;
    this.servers = found.servers;
    this.withPassword = found.withPassword;
    this.limit = found.limit;
    this.clearAfterPlay = found.clearAfterPlay;
  }

  async loadGames(): Promise<void> {
    const games = await call<NetworkGame[] | null>("network_games", {}, null);
    if (games) this.games = games;
  }

  /** A null password keeps the stored one. */
  async save(server: Server, password: string | null): Promise<Server> {
    const saved = await call("network_save_server", { server, password }, { ...server, id: server.id || "preview" });
    if (preview) this.servers = [...this.servers.filter((s) => s.id !== saved.id), saved];
    await this.load();
    return saved;
  }

  async remove(id: string): Promise<void> {
    await call("network_remove_server", { id }, undefined);
    if (preview) this.servers = this.servers.filter((s) => s.id !== id);
    await this.load();
  }

  browse(server: string, path: string): Promise<ServerChild[]> {
    return call("network_browse", { server, path }, PREVIEW_CHILDREN);
  }

  /** Servers that announce SMB on this network; phones only. */
  find(): Promise<FoundServer[]> {
    return call("plugin:storage|find_servers", {}, [{ name: "NAS", host: "192.168.1.20" }]);
  }

  /** Returns the new local folder. */
  add(server: string, path: string, syncSaves: boolean, onProgress: (step: NetworkProgress) => void): Promise<string> {
    if (preview) return Promise.resolve("/preview");
    const progress = new Channel<NetworkProgress>();
    progress.onmessage = onProgress;
    return invokeHost("network_add", { server, path, syncSaves, progress });
  }

  /** Cancelling pauses the download; what arrived stays. */
  async download(id: string, onProgress: (step: NetworkProgress) => void): Promise<void> {
    try {
      if (preview) return;
      const progress = new Channel<NetworkProgress>();
      progress.onmessage = onProgress;
      await invokeHost("network_download", { id, progress });
    } finally {
      await this.loadGames();
    }
  }

  /** Deletes the copy of a folder that `add` returned. */
  async discard(folder: string): Promise<void> {
    const id = folder.split("/").at(-2);
    // The storage page lists a copy that could not be deleted.
    if (id) await call("delete_game_copy", { id }, undefined).catch(() => {});
  }

  async free(id: string): Promise<void> {
    await call("network_free", { id }, undefined);
    await this.loadGames();
  }

  savesOf(gameId: string): GameSaves | undefined {
    return this.games.flatMap((copy) => copy.saves).find((saves) => saves.gameId === gameId);
  }

  async syncSaves(gameId: string, on: boolean): Promise<void> {
    await call("network_sync_saves", { gameId, on }, undefined);
    const saves = preview && this.savesOf(gameId);
    if (saves) saves.sync = on;
    await this.loadGames();
    if (on) await this.sendSaves(gameId);
  }

  async sendSaves(gameId: string): Promise<void> {
    try {
      await call("network_send_saves", { gameId }, undefined);
    } finally {
      await this.loadGames();
    }
  }

  saveSides(gameId: string): Promise<SaveSides | null> {
    return call("network_saves_conflict", { gameId }, null);
  }

  /** Keeps this device's saves or the server's; the others are backed up. */
  resolveSaves(gameId: string, id: string, here: boolean): Promise<void> {
    return call("network_resolve_saves", { gameId, id, here }, undefined);
  }

  async setLimit(limit: number, clearAfterPlay: boolean): Promise<void> {
    await call("network_set_limit", { limit, clearAfterPlay }, undefined);
    this.limit = limit;
    this.clearAfterPlay = clearAfterPlay;
    await this.loadGames();
  }

  cancel(): void {
    void call("network_cancel", {}, undefined);
  }
}

export const network = new Network();
