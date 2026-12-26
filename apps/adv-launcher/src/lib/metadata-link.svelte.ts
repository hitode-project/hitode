import { emit } from "@tauri-apps/api/event";
import { call, inTauri } from "./bridge";
import { searchNovels } from "./cover-art";
import { previewEnrich, previewWorks } from "./fake-import";
import type { LibraryGame, Work } from "./host";
import { t } from "./i18n.svelte";
import { library } from "./library.svelte";
import {
  SOURCES,
  automaticSources,
  fromNovel,
  isTitleQuery,
  workFacts,
  type Candidate,
  type CharacterCatalog,
  type CharacterRoster,
  type Source,
} from "./metadata";
import { prefs } from "./prefs.svelte";
import type { Game } from "./types";

// Searches and links works at any source. The browser preview changes its
// sample library in memory and asks nobody.

/** Explains a catalog command's error. The host's own text is for diagnosis. */
export function explainMetadata(error: unknown): string {
  const text = error instanceof Error ? error.message : String(error);
  const [, source, problem] = /^(VNDB|NextMoe|Bangumi) (unreachable|rate limit|unavailable: )/.exec(text) ?? [];
  if (problem === "unreachable") return t("连不上 {0}，请检查网络后重试。", source);
  if (problem === "rate limit") return t("{0} 请求过于频繁，请稍后再试。", source);
  if (problem || /^Invalid \w+ (?:result|work|roster|reference|identifier)$/.test(text)) {
    return t("资料来源暂时无法使用，请稍后重试。");
  }
  if (/^(?:Enter a (?:title|name)|Use a (?:VNDB|Bangumi)|Invalid VNDB link|Invalid Bangumi subject|This link does not name a work|Select a(?:n entry)?)/.test(text)) {
    return t("请输入作品名称，或所选来源的作品 ID、链接。");
  }
  if (text.endsWith("has no such record") || text.endsWith("entry not found")) return t("没有找到作品");
  if (text.startsWith("Cover download failed")) return t("封面下载失败，请检查网络后重试。");
  if (text.startsWith("Cover changed")) return t("封面已更新，请重新选择。");
  if (/cover|image host/i.test(text)) return t("这张封面无法使用，请换一张。");
  return text;
}

export interface CandidatePage {
  results: Candidate[];
  more: boolean;
}

/** Looks a name, id or link up at one source, which the caller names on screen. */
export async function searchWorks(source: Source, query: string, page = 1): Promise<CandidatePage> {
  if (source === "vndb") {
    const found = await searchNovels(query, page);
    return { results: found.results.map(fromNovel), more: found.more };
  }
  if (!inTauri) return { results: previewWorks(source, query), more: false };
  return call<{ results: Work[]; more: boolean }>("metadata_search", { source, query, page }, { results: [], more: false });
}

/** Fetches localized character names on demand for the translation glossary. */
export async function fetchCharacters(catalog: CharacterCatalog): Promise<CharacterRoster> {
  return call<CharacterRoster>("metadata_characters", { source: catalog.source, work: catalog.work }, { names: [], missed: 0 });
}

/** Unified reactive multi-catalog search controller; drops late pages from superseded queries. */
export class WorkSearch {
  source = $state<Source>("vndb");
  results = $state.raw<Candidate[]>([]);
  busy = $state(false);
  more = $state(false);
  searched = $state(false);
  error = $state("");
  #request = 0;
  #page = 0;
  #query = $state("");

  /** Whether the last search was for a title that other catalogs also understand. */
  readonly byTitle = $derived(isTitleQuery(this.source, this.#query));

  constructor(source: Source = "vndb", initial?: CandidatePage, query = "") {
    this.source = source;
    if (initial) {
      this.results = initial.results;
      this.more = initial.more;
      this.searched = true;
      this.#page = 1;
      this.#query = query;
    }
  }

  get placeholder(): string {
    return this.source === "nextmoe"
      ? t("名称或作品 ID")
      : t("名称、作品 ID 或 {0} 链接", SOURCES[this.source].name);
  }

  seed(items: Candidate[]): void {
    this.results = items;
  }

  select(source: Source): void {
    this.#request++;
    this.source = source;
    this.results = [];
    this.busy = this.more = this.searched = false;
    this.error = "";
  }

  async search(input: string, next = false, at: Source = this.source): Promise<CandidatePage | null> {
    const query = next ? this.#query : input.trim();
    if ((inTauri && !query) || this.busy) return null;
    if (!next) this.select(at);
    const id = ++this.#request;
    const page = next ? this.#page + 1 : 1;
    this.busy = true;
    this.error = "";
    try {
      const found = await searchWorks(at, query, page);
      if (id !== this.#request) return null;
      this.results = next ? [...this.results, ...found.results] : found.results;
      this.more = found.more;
      this.#query = query;
      this.#page = page;
      this.searched = true;
      return found;
    } catch (e) {
      if (id === this.#request) this.error = explainMetadata(e);
      return null;
    } finally {
      if (id === this.#request) this.busy = false;
    }
  }
}

function put(entry: LibraryGame | null): void {
  if (!entry) throw Error(t("保存失败"));
  library.put(entry);
  delete library.revealed[entry.id];
}

/** In the preview: shows what is linked now. */
export function refreshPreview(game: Game): void {
  const { brand, year, cover, banner } = workFacts(game, prefs.sourceOrder);
  game.brand = brand;
  game.year = year;
  game.coverUrl = game.customCover ?? cover;
  game.immersiveUrl = game.immersiveCover ?? banner ?? game.coverUrl;
}

/** Links an entry outside VNDB; its VNDB entry becomes the main link when it names one. */
export async function linkWork(id: string, work: Candidate, title: string): Promise<void> {
  if (inTauri) {
    put(
      await call<LibraryGame | null>(
        "metadata_apply",
        { id, source: work.source, work: work.id, title, quality: prefs.coverQuality },
        null,
      ),
    );
    return;
  }
  const game = library.get(id);
  if (!game || work.source === "vndb") return;
  const { novel: _, source, ...entry } = work;
  game.title = title;
  game.works = [{ ...entry, source }, ...(game.vndb ? (game.works ?? []).filter((old) => old.source !== source) : [])];
  refreshPreview(game);
}

/**
 * Adds what the given sources know about the linked work. One source at a time:
 * a failure is reported, and what the others found stays.
 */
export async function enrich(id: string, sources: readonly Work["source"][]): Promise<void> {
  if (!sources.length) return;
  if (inTauri) {
    const failures: string[] = [];
    for (const source of sources) {
      try {
        put(await call<LibraryGame | null>("metadata_enrich", { id, sources: [source], quality: prefs.coverQuality }, null));
      } catch (error) {
        failures.push(`${SOURCES[source].name}: ${explainMetadata(error)}`);
      }
    }
    if (failures.length) throw Error(failures.join("\n"));
    return;
  }
  const game = library.get(id);
  if (!game) return;
  const works = game.works ?? [];
  const found = previewEnrich(game, sources).filter((next) => !works.some((work) => work.source === next.source));
  game.works = [...works, ...found];
}

/** After linking: asks the sources the player has allowed. The link stands without them. */
export function enrichAllowed(id: string): void {
  void enrich(id, automaticSources(prefs)).catch(() => {});
}

/** Asks NextMoe about every game linked to VNDB that lacks a NextMoe entry or banner. */
export async function fillFromNextmoe(signal?: AbortSignal): Promise<number> {
  if (signal?.aborted) return 0;
  if (inTauri) {
    const operation = signal ? crypto.randomUUID() : null;
    const cancel = () => { void emit("metadata_fill_cancel", operation).catch(console.error); };
    signal?.addEventListener("abort", cancel, { once: true });
    try {
      const changed = await call<LibraryGame[]>("metadata_fill", { quality: prefs.coverQuality, operation }, []);
      if (changed.length) await library.refresh();
      return changed.length;
    } finally {
      signal?.removeEventListener("abort", cancel);
    }
  }
  const games = library.games.filter(lacksNextmoe);
  for (const game of games) {
    if (signal?.aborted) break;
    await enrich(game.id, ["nextmoe"]);
  }
  return games.filter((game) => !lacksNextmoe(game)).length;
}

export function lacksNextmoe(game: Game): boolean {
  return (
    !!game.vndb &&
    !game.works?.some(
      (work) => work.source === "nextmoe" && !!(work.banner || work.banner_image || work.bannerImage),
    )
  );
}

/** Removes one source, or the whole link. */
export async function unlink(id: string, source: Source | null = null): Promise<void> {
  if (inTauri) {
    put(await call<LibraryGame | null>("metadata_unlink", { id, source }, null));
    return;
  }
  const game = library.get(id);
  if (!game) return;
  if (!source || source === "vndb") game.vndb = null;
  if (!source) game.works = [];
  else if (source !== "vndb") game.works = (game.works ?? []).filter((work) => work.source !== source);
  refreshPreview(game);
}
