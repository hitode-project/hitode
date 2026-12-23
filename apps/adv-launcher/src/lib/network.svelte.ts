import { Channel } from "@tauri-apps/api/core";
import { call, invokeHost, onHostEvent, preview } from "./bridge";
import { t } from "./i18n.svelte";

// Games on SMB and WebDAV servers (HOST-NET-5 to HOST-NET-8).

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
  path: string;
  cached: number;
  total: number;
  /** The player asked for the whole game; it stays until it is freed. */
  kept: boolean;
  /** Kept and complete. */
  offline: boolean;
}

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
  network_denied: "服务器拒绝了这个账号，请检查用户名和密码。",
  network_address: "地址不完整或格式不对。WebDAV 地址要以 https:// 开头。",
  network_insecure: "这个地址没有加密。请改用 https://，或打开“允许非 HTTPS 连接”。",
  network_missing: "服务器上找不到这个文件夹。",
  network_changed: "服务器上的游戏文件变了，请退出游戏后重新开始。",
  network_unsupported: "这个文件夹无法边玩边下：服务器不支持读取文件的一部分，或文件过多。",
  network_busy: "服务器请求过于频繁，请稍后再试。",
  network_unreachable: "连不上服务器，请检查网络和服务器是否开着。",
  network_storage: "本机空间不足。",
  network_no_server: "这个游戏的服务器已被移除，请重新添加服务器。",
  network_in_use: "还有游戏在用这个服务器，请先删除这些游戏的本地副本。",
  network_incomplete: "请先全部下载，再复制到其他位置。",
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
    { id: "star-island", server: "NAS", path: "games/Star Island", cached: 380 * MB, total: 3482 * MB, kept: false, offline: false },
  ] : []);
  /** Set while the running game waits noticeably for its server. */
  waiting = $state<Waiting | null>(null);

  constructor() {
    onHostEvent<Waiting | null>("network_waiting", (waiting) => (this.waiting = waiting));
    onHostEvent("game_finished", () => (this.waiting = null));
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
  add(server: string, path: string, onProgress: (step: NetworkProgress) => void): Promise<string> {
    if (preview) return Promise.resolve("/preview");
    const progress = new Channel<NetworkProgress>();
    progress.onmessage = onProgress;
    return invokeHost("network_add", { server, path, progress });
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
