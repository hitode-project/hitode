import { call, inTauri, onHostEvent } from "./bridge";
import { androidStorage, permissionBlocked } from "./android-access.svelte";
import { device } from "./device.svelte";
import { forgetReplacedCover } from "./cover-upscale.svelte";
import { network } from "./network.svelte";
import { uploadMinutes } from "./play-sync.svelte";
import { fakeLibrary, fakeRecords } from "./fake";
import {
  libraryDeleteRecord,
  libraryInspect,
  libraryList,
  libraryPickFolder,
  libraryRecords,
  libraryReimport,
  libraryRemove,
  libraryReorder,
  libraryRestore,
  libraryUpdate,
  type Codepage,
  type GamePatch,
  type LibraryGame,
  type PlayRecord,
} from "./host";
import { countPlayability, filterByPlayability, placeAmong, recentGames, searchTerms, sortGames } from "./arrange";
import { lastGame } from "./last-game.svelte";
import { workFacts } from "./metadata";
import { appearance, prefs, savePrefs } from "./prefs.svelte";
import { dayWindow } from "./stats";
import { storageSize, takeCopyableUri } from "./storage";
import type { Game, LibraryFilter, PlayabilityFilter } from "./types";

export function isGamePlayable(game: Game): boolean {
  return game.offline === null && !permissionBlocked(game);
}

export const LIBRARY_FILTERS = [
  { filter: "all", label: "全部游戏", short: "全部", icon: "grid" },
  { filter: "recent", label: "最近游玩", short: "最近", icon: "clock" },
  { filter: "favorite", label: "收藏", short: "收藏", icon: "star" },
  { filter: "unstarted", label: "未开始", short: "未开始", icon: "unstarted" },
] as const;

export interface UnlinkedMatchInput {
  gameId: string;
  folder: string;
  exe: string;
  codepage: Codepage;
}

export interface UnlinkedMatch extends UnlinkedMatchInput {
  gameTitle: string;
  confidence: "fingerprint" | "metadata" | "title";
}

export function matchUnlinked(root: string, maxDepth = 3): Promise<UnlinkedMatch[]> {
  return call("library_match_unlinked", { root, maxDepth }, []);
}

export async function applyUnlinkedMatches(matches: UnlinkedMatchInput[]): Promise<number> {
  const count = await call("library_apply_unlinked_matches", { matches }, 0);
  if (count) await library.refresh();
  return count;
}

const COVERS = 12;

/** A stable placeholder cover (cv1…cv12) until real cover art is wired. */
export function placeholderCover(id: string): string {
  let h = 2166136261;
  for (const ch of id) h = Math.imul(h ^ (ch.codePointAt(0) ?? 0), 16777619);
  return `cv${((h >>> 0) % COVERS) + 1}`;
}

/** The page model of a library entry, including the linked work. */
export function toGame(g: LibraryGame, now: number, days = dayWindow(now, 0, 30)): Game {
  const facts = workFacts(g, prefs.sourceOrder);
  const bannerNsfw = (g.works ?? []).some(
    (w) => !!w.banner && ((w.banner_image ?? w.bannerImage)?.sexual ?? 0) >= 1,
  );
  return {
    id: g.id,
    title: g.title,
    vndb: g.vndb,
    works: g.works ?? [],
    customCover: g.customCover ?? null,
    coverUrl: g.customCover ?? facts.cover,
    immersiveCover: g.immersiveCover ?? null,
    immersiveUrl: g.immersiveCover ?? facts.banner ?? g.customCover ?? facts.cover,
    brand: facts.brand,
    year: facts.year,
    cover: placeholderCover(g.id),
    codepage: g.codepage,
    path: g.folder,
    exe: g.exe,
    lastPlayed: g.lastPlayed,
    playMinutes: Math.round(g.playSeconds / 60),
    favorite: g.favorite,
    nsfw: g.nsfw || bannerNsfw,
    offline: g.offline,
    daily: days(g.daily),
    history: g.daily,
    lastSummary: g.lastRun?.summary ?? null,
    sessions30: g.sessions.length,
    setup: g.setup ?? null,
  };
}

/** Converts an archived host play record into the shared Game shape for stats and save labels. */
export function recordToGame(r: PlayRecord, now: number, days = dayWindow(now, 0, 30)): Game {
  const facts = workFacts(r, prefs.sourceOrder);
  return {
    id: r.id,
    title: r.title,
    vndb: r.vndb,
    works: r.works ?? [],
    customCover: r.customCover ?? null,
    coverUrl: r.customCover ?? facts.cover,
    immersiveCover: r.immersiveCover ?? null,
    immersiveUrl: r.immersiveCover ?? facts.banner ?? r.customCover ?? facts.cover,
    brand: facts.brand,
    year: facts.year,
    cover: placeholderCover(r.id),
    codepage: r.codepage,
    path: "",
    exe: r.exe,
    lastPlayed: r.lastPlayed,
    playMinutes: Math.round(r.playSeconds / 60),
    favorite: r.favorite,
    nsfw: r.nsfw,
    offline: null,
    daily: days(r.daily),
    history: r.daily,
    lastSummary: null,
    sessions30: r.sessions.length,
    setup: null,
    archived: true,
    archivedAt: r.archivedAt,
  };
}

/**
 * The game library as the launcher shows it. In Tauri it mirrors the Rust
 * library (library_* commands) and reloads after every game ends; in a plain
 * browser (`pnpm dev`) it shows fake data and changes stay in memory.
 */
class Library {
  games = $state<Game[]>(inTauri ? [] : fakeLibrary());
  // Lazy derived indexes follow replacements, reorders and edits to the
  // fields they read. Neither typing nor a drag preview changes the source.
  #byId = $derived(new Map(this.games.map((game) => [game.id, game] as const)));
  #terms = $derived(new Map(this.games.map((game) => [game, searchTerms(game)] as const)));
  #ordered = $derived(sortGames(this.games, prefs.librarySort));
  /** Archived play records for games removed from the active library. */
  records = $state<Game[]>(inTauri ? [] : fakeRecords());
  /** Adult covers the user revealed this session; they blur again on restart. */
  revealed = $state<Record<string, boolean>>({});
  /** The time the play statistics are measured against; refreshed with the list. */
  now = $state(Date.now());
  #recentNow = $state(Date.now());
  #recent = $derived(recentGames(this.games, this.#recentNow));
  #recentSet = $derived(new Set(this.#recent.items));
  #counts = $derived.by(() => {
    let favorite = 0;
    let unstarted = 0;
    for (const game of this.games) {
      if (game.favorite) favorite++;
      if (game.lastPlayed === null) unstarted++;
    }
    return {
      all: this.games.length,
      recent: this.#recent.items.length,
      favorite,
      unstarted,
    };
  });
  /** An explicit detail destination or a return from a completed session. */
  focus = $state<string | { afterPlay: string } | null>(null);
  /** Game id currently running through `relocate`, and any copy progress status. */
  relocating = $state<string | null>(null);
  relocateStatus = $state("");
  /** Why the last `relocate` failed. */
  relocateError = $state<{ id: string; message: string } | null>(null);

  /** Removed entries as the host returned them, for undo. */
  #removed: { entry: LibraryGame | null; game: Game; index: number } | null = null;
  loading = $state(inTauri);
  refreshing = $state(false);
  #loaded = !inTauri;
  #seq = 0;

  constructor() {
    // Expire entries even while the library stays open, without polling.
    $effect.root(() => {
      $effect(() => {
        const { nextChange } = this.#recent;
        if (!Number.isFinite(nextChange)) return;
        const delay = Math.min(2_147_483_647, Math.max(0, nextChange - Date.now()));
        const timer = setTimeout(() => { this.#recentNow = Date.now(); }, delay);
        return () => clearTimeout(timer);
      });
    });
    if (!inTauri) return;
    void this.refresh();
    onHostEvent("game_finished", () => void this.refresh());
    window.addEventListener("online", () => this.#retryMinutes());
    if (typeof document !== "undefined") {
      document.addEventListener("visibilitychange", () => {
        if (!document.hidden && !this.#loaded) void this.refresh();
      });
    }
  }

  #retryMinutes() {
    if (prefs.trackPlayTime) for (const game of this.games) void uploadMinutes(game, true);
  }

  async refresh(): Promise<void> {
    if (!inTauri) return;
    const seq = ++this.#seq;
    try {
      const [list, recs] = await Promise.all([libraryList(), libraryRecords()]);
      if (seq !== this.#seq) return;
      const firstLoad = !this.#loaded;
      this.#loaded = true;
      this.now = Date.now();
      this.#recentNow = this.now;
      const days = dayWindow(this.now, 0, 30);
      this.games = list.map((g) => toGame(g, this.now, days));
      if (firstLoad) this.#retryMinutes();
      this.records = recs.map((r) => recordToGame(r, this.now, days));
    } catch (error) {
      console.error("library_list failed", error);
    } finally {
      if (seq === this.#seq) this.loading = false;
    }
  }

  async refreshAvailability(): Promise<void> {
    if (this.refreshing) return;
    this.refreshing = true;
    try {
      await Promise.all([
        this.refresh(),
        inTauri && device.platform === "android" ? androidStorage.refresh().catch(() => {}) : Promise.resolve(),
        inTauri && !device.windowsNative ? network.loadGames().catch(() => {}) : Promise.resolve(),
      ]);
    } finally {
      this.refreshing = false;
    }
  }

  /** The game to select when the library screen opens; reading it clears it. */
  takeFocus(): { id: string; afterPlay: boolean } | null {
    const next = this.focus;
    this.focus = null;
    if (next === null) return null;
    return typeof next === "string" ? { id: next, afterPlay: false } : { id: next.afterPlay, afterPlay: true };
  }

  get(id: string): Game | undefined {
    return this.#byId.get(id);
  }

  record(id: string): Game | undefined {
    return this.records.find((r) => r.id === id);
  }

  /** Active library games plus archived play records, for play statistics. */
  get allForStats(): Game[] {
    if (!this.records.length) return this.games;
    const active = this.#byId;
    return [...this.games, ...this.records.filter((r) => !active.has(r.id))];
  }

  /** Drag previews already carry the visible order, including the current filter. */
  visible(
    filter: LibraryFilter,
    query: string,
    preview: string[] | null,
    playability: PlayabilityFilter = prefs.libraryPlayability,
  ): Game[] {
    if (preview) {
      const result: Game[] = [];
      const games = this.#byId;
      for (const id of preview) {
        const game = games.get(id);
        if (game) result.push(game);
      }
      return result;
    }
    const q = query.trim().toLowerCase();
    // Stable sorts retain library order for ties, even when filtered later.
    if (!q && filter === "all" && playability === "all") return this.#ordered;
    const terms = q ? this.#terms : null;
    const recent = filter === "recent" ? this.#recentSet : null;
    const base = this.#ordered.filter((g) => {
      if (recent && !recent.has(g)) return false;
      if (filter === "favorite" && !g.favorite) return false;
      if (filter === "unstarted" && g.lastPlayed !== null) return false;
      return !terms || terms.get(g)!.some((term) => term.includes(q));
    });
    return filterByPlayability(base, playability, isGamePlayable);
  }

  playabilityCounts(filter: LibraryFilter, query = ""): { all: number; playable: number; unplayable: number } {
    return countPlayability(this.visible(filter, query, null, "all"), isGamePlayable);
  }

  /**
   * Keeps the order `visible` shows after `id` was moved in it, as the custom
   * order: the current sort becomes the custom order first, so nothing else
   * on screen moves, and games outside `visible` keep their places.
   */
  move(visible: string[], id: string): void {
    const order = placeAmong(this.#ordered.map((g) => g.id), visible, id);
    prefs.librarySort = "custom";
    savePrefs();
    void this.#reorder(order);
  }

  async #reorder(ids: string[]): Promise<void> {
    const byId = this.#byId;
    this.games = ids.map((id) => byId.get(id)!);
    if (!inTauri) return;
    try {
      await libraryReorder(ids);
    } catch (error) {
      console.error("library_reorder failed", error);
      await this.refresh();
    }
  }

  count(filter: LibraryFilter): number {
    return this.#counts[filter];
  }

  /** Re-applies source priority (`prefs.sourceOrder`) to loaded games and archived records. */
  applySourceOrder(): void {
    const apply = (game: Game) => {
      const facts = workFacts(game, prefs.sourceOrder);
      game.brand = facts.brand;
      game.year = facts.year;
      game.coverUrl = game.customCover ?? facts.cover;
      game.immersiveUrl = game.immersiveCover ?? facts.banner ?? game.coverUrl;
    };
    for (const game of this.games) apply(game);
    for (const record of this.records) apply(record);
  }

  /** Puts an entry the host returned in place of the one with its id (or appends it). */
  put(entry: LibraryGame): Game {
    const game = toGame(entry, this.now);
    const index = this.games.findIndex((g) => g.id === entry.id);
    if (index < 0) this.games = [...this.games, game];
    else {
      const old = this.games[index]!;
      this.games[index] = game;
      for (const url of new Set([old.coverUrl, old.immersiveUrl])) {
        if (url && url !== game.coverUrl && url !== game.immersiveUrl &&
            !this.games.some((g) => g.coverUrl === url || g.immersiveUrl === url) &&
            !this.records.some((r) => r.coverUrl === url || r.immersiveUrl === url)) {
          forgetReplacedCover(url);
        }
      }
    }
    if (this.records.some((r) => r.id === entry.id)) {
      this.records = this.records.filter((r) => r.id !== entry.id);
    }
    return game;
  }

  /** Removes a game from the library (its files stay); the last removal can be undone. */
  async remove(id: string): Promise<void> {
    const index = this.games.findIndex((g) => g.id === id);
    const game = this.games[index];
    if (!game) throw new Error("game not found");
    const entry = inTauri ? await libraryRemove(id) : null;
    this.#removed = { entry, game, index };
    this.games = this.games.filter((g) => g.id !== id);
    if (inTauri) {
      void libraryRecords().then((recs) => {
        const days = dayWindow(this.now, 0, 30);
        this.records = recs.map((r) => recordToGame(r, this.now, days));
      }).catch((error) => console.error("library_records failed", error));
    } else if (game.playMinutes > 0 || game.lastPlayed !== null) {
      const archived: Game = { ...game, path: "", offline: null, archived: true, archivedAt: Date.now() };
      this.records = [...this.records.filter((r) => r.id !== id), archived];
    }
  }

  /** Puts the last removed game back where it was. */
  async undoRemove(id: string): Promise<boolean> {
    const removed = this.#removed;
    if (!removed || removed.game.id !== id) return false;
    if (removed.entry) await libraryRestore(removed.entry, removed.index);
    if (this.#removed === removed) this.#removed = null;
    if (this.get(id)) return true;
    this.records = this.records.filter((r) => r.id !== removed.game.id);
    const games = [...this.games];
    games.splice(Math.min(removed.index, games.length), 0, removed.game);
    this.games = games;
    return true;
  }

  /** Re-imports an archived play record by picking a game folder, restoring its id, stats and saves. */
  async reimportRecord(id: string): Promise<Game | null> {
    if (this.relocating !== null) return null;
    const rec = this.record(id);
    if (!rec) return null;
    if (!inTauri) {
      const { archived: _a, archivedAt: _t, ...base } = rec;
      const restored: Game = {
        ...base,
        path: `~/Games/${rec.title}`,
        offline: null,
      };
      this.records = this.records.filter((r) => r.id !== id);
      this.games = [...this.games, restored];
      return restored;
    }
    this.relocating = id;
    this.relocateStatus = "";
    let total = 0;
    try {
      const folder = await libraryPickFolder({
        signal: new AbortController().signal,
        onSize: (bytes) => {
          total = bytes;
          this.relocateStatus = storageSize(bytes);
        },
        onProgress: (progress) => {
          this.relocateStatus = `${storageSize(total)} · ${total ? Math.min(100, Math.floor(progress.bytes * 100 / total)) : 100}%`;
        },
      });
      takeCopyableUri();
      if (!folder) return null;
      this.relocateStatus = "";
      const inspection = await libraryInspect(folder);
      if (!inspection || !inspection.exes.length) return null;
      const same = inspection.exes.find((e) => e.path.toLowerCase() === rec.exe.toLowerCase());
      const suggested = inspection.suggested === null ? undefined : inspection.exes[inspection.suggested];
      const chosen = same ?? suggested ?? inspection.exes[0];
      if (!chosen) return null;
      const restored = await libraryReimport(id, inspection.folder, chosen.path, chosen.codepage);
      if (!restored) return null;
      const game = this.put(restored);
      await this.refresh();
      return game;
    } catch (error) {
      console.error("reimporting archived record failed", error);
      return null;
    } finally {
      this.relocating = null;
      this.relocateStatus = "";
    }
  }

  /** Permanently deletes an archived play record (its saves are untouched). */
  async deleteRecord(id: string): Promise<void> {
    if (inTauri) {
      await libraryDeleteRecord(id);
    }
    this.records = this.records.filter((r) => r.id !== id);
  }

  /** 找回: points a missing game at the folder the user picks, keeping its main program if it is there. */
  async relocate(id: string): Promise<boolean> {
    if (this.relocating !== null) return false;
    const game = this.get(id);
    if (!game) return false;
    if (!inTauri) {
      game.offline = null;
      return true;
    }
    this.relocating = id;
    this.relocateStatus = "";
    this.relocateError = null;
    let total = 0;
    try {
      const folder = await libraryPickFolder({
        signal: new AbortController().signal,
        onSize: (bytes) => {
          total = bytes;
          this.relocateStatus = storageSize(bytes);
        },
        onProgress: (progress) => {
          this.relocateStatus = `${storageSize(total)} · ${total ? Math.min(100, Math.floor(progress.bytes * 100 / total)) : 100}%`;
        },
      });
      takeCopyableUri();
      if (!folder) return false;
      this.relocateStatus = "";
      const inspection = await libraryInspect(folder);
      if (!inspection) return false;
      const exes = inspection.exes.map((e) => e.path);
      // The same main program by name when the new folder has it, else the suggestion.
      const same = exes.find((e) => e.toLowerCase() === game.exe.toLowerCase());
      const suggested = inspection.suggested === null ? undefined : exes[inspection.suggested];
      const exe = same ?? suggested;
      if (!exe) return false;
      const updated = await libraryUpdate(id, { folder: inspection.folder, exe });
      if (updated) this.put(updated);
      await this.refresh();
      return updated !== null;
    } catch (error) {
      console.error("relocating the game failed", error);
      this.relocateError = { id, message: String(error) };
      return false;
    } finally {
      this.relocating = null;
      this.relocateStatus = "";
    }
  }

  async toggleFavorite(id: string): Promise<void> {
    const game = this.get(id);
    if (game) await this.#update(game, { favorite: !game.favorite }, () => (game.favorite = !game.favorite));
  }

  /** 隐藏封面: blurs the cover in the library until revealed. */
  async toggleNsfw(id: string): Promise<void> {
    const game = this.get(id);
    if (game) await this.#update(game, { nsfw: !game.nsfw }, () => (game.nsfw = !game.nsfw));
  }

  async rename(id: string, title: string): Promise<void> {
    const game = this.get(id);
    if (!game) throw new Error("game not found");
    if (!inTauri) { game.title = title; return; }
    const updated = await libraryUpdate(id, { title });
    if (updated) this.put({ ...updated, offline: game.offline });
  }

  /** The program the game runs and its code page. */
  async setRun(id: string, patch: { exe?: string; codepage?: Codepage }): Promise<void> {
    const game = this.get(id);
    if (!game) throw new Error("Missing game");
    await this.#update(game, patch, () => Object.assign(game, patch), true);
  }

  async #update(game: Game, patch: GamePatch, fake: () => void, propagate = false): Promise<void> {
    if (!inTauri) {
      fake();
      return;
    }
    try {
      const updated = await libraryUpdate(game.id, patch);
      if (!updated && propagate) throw new Error("Missing game");
      if (updated) {
        // The list carries offline state; an update reply does not.
        this.put({ ...updated, offline: game.offline });
      }
    } catch (error) {
      if (propagate) throw error;
      console.error("library_update failed", error);
    }
  }
}

export const library = new Library();

/** One visit to the library. Swapping the layout must not reopen a dismissed
 * capsule or depend on the order in which the two layouts mount and unmount. */
export class LibraryView {
  #selectedId = $state<string | null>(null);
  #detailOpen = $state(false);
  compactId = $state<string | null>(null);
  dismissed = $state(false);

  constructor() {
    const focus = library.takeFocus();
    if (focus) {
      lastGame.id = focus.id;
      lastGame.open = !(focus.afterPlay && appearance.floatingLibrary);
    }
    if (lastGame.open) {
      this.#selectedId = lastGame.id;
      this.#detailOpen = true;
    } else this.compactId = lastGame.id;
  }

  get selectedId() { return this.#selectedId; }
  /** Clearing the selection keeps the last game. */
  set selectedId(id: string | null) {
    this.#selectedId = id;
    if (id) lastGame.id = id;
  }

  get detailOpen() { return this.#detailOpen; }
  set detailOpen(open: boolean) {
    this.#detailOpen = open;
    lastGame.open = open;
  }

  clearSelection() {
    this.selectedId = null;
    this.detailOpen = false;
  }

  /** The toast and the undo command refer to the same completed removal. */
  removal = $state<{ id: string; title: string; busy: boolean; failed: boolean } | null>(null);

  removed(game: Game, deletedFiles: boolean): void {
    this.removal = deletedFiles ? null : { id: game.id, title: game.title, busy: false, failed: false };
  }

  async undoRemoval(): Promise<string | null> {
    const notice = this.removal;
    if (!notice || notice.busy) return null;
    notice.busy = true;
    try {
      const restored = await library.undoRemove(notice.id);
      if (this.removal === notice) this.removal = null;
      return restored ? notice.id : null;
    } catch {
      notice.failed = true;
      return null;
    } finally {
      notice.busy = false;
    }
  }

  dismiss = () => { this.dismissed = true; };
}
