import { call, inTauri } from "./bridge";
import type { Novel } from "./host";
import { previewNovels } from "./fake-import";
import { t } from "./i18n.svelte";

export type MetadataSource = "vndb" | "nextmoe" | "bangumi";
export const metadataSources: { value: MetadataSource; label: string; host: string }[] = [
  { value: "vndb", label: "VNDB", host: "vndb.org" },
  { value: "nextmoe", label: "NextMoe", host: "api.nextmoe.dev" },
  { value: "bangumi", label: "Bangumi", host: "api.bgm.tv" },
];

export function sourceInfo(source: MetadataSource) {
  return metadataSources.find((s) => s.value === source)!;
}

export function sourceOf(id: string): MetadataSource {
  if (id.startsWith("nextmoe:")) return "nextmoe";
  if (id.startsWith("bangumi:")) return "bangumi";
  return "vndb";
}

export function workLabel(id: string): string {
  return `${sourceInfo(sourceOf(id)).label} · ${id.slice(id.indexOf(":") + 1)}`;
}

export function workTitles(work: Novel) {
  const vndb = sourceOf(work.id) === "vndb";
  const alternate = work.alttitle && work.alttitle !== work.title ? work.alttitle : null;
  return vndb
    ? { main: alternate || work.title, other: alternate && work.title, lang: "ja" }
    : { main: work.title, other: alternate, lang: alternate ? "zh" : undefined };
}

export function workUrl(id: string): string | null {
  if (/^v[1-9]\d*$/.test(id)) return `https://vndb.org/${id}`;
  if (/^bangumi:[1-9]\d*$/.test(id)) return `https://bgm.tv/subject/${id.slice(8)}`;
  return null;
}

export function vndbId(work: Novel): string | null {
  const id = sourceOf(work.id) === "vndb" ? work.id : work.vndbId;
  return id && /^v[1-9]\d*$/.test(id) ? id : null;
}

export type Candidates = { results: Novel[]; more: boolean };

export async function searchNovels(source: MetadataSource, query: string, page = 1): Promise<Candidates> {
  if (!inTauri) return { results: previewNovels(query), more: false };
  return call<Candidates>("metadata_search", { source, query, page }, { results: [], more: false });
}

/** One source per search. A late page must never replace another source's results. */
export class MetadataSearch {
  source = $state<MetadataSource>("vndb");
  results = $state.raw<Novel[]>([]);
  busy = $state(false);
  more = $state(false);
  searched = $state(false);
  error = $state("");
  #request = 0;
  #page = 0;
  #query = $state("");
  /** Whether the last search was for a title that other sources understand. */
  byTitle = $derived(!/^(?:bangumi:)?\d+$|^(?:https?:\/\/)?(?:bgm\.tv|bangumi\.tv|chii\.in)\//.test(this.#query));

  constructor(source: MetadataSource, initial?: Candidates, query = "") {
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
    return this.source === "nextmoe" ? t("名称或作品 ID") : t("名称、作品 ID 或 {0} 链接", sourceInfo(this.source).label);
  }

  select(source: MetadataSource): void {
    this.#request++;
    this.source = source;
    this.results = [];
    this.busy = this.more = this.searched = false;
    this.error = "";
  }

  async search(input: string, next: boolean) {
    const query = next ? this.#query : input.trim();
    if (!query || this.busy) return;
    if (!next) this.select(this.source);
    const id = ++this.#request;
    const page = next ? this.#page + 1 : 1;
    this.busy = true;
    this.error = "";
    try {
      const found = await searchNovels(this.source, query, page);
      if (id !== this.#request) return;
      this.results = next ? [...this.results, ...found.results] : found.results;
      this.more = found.more;
      this.#query = query;
      this.#page = page;
      this.searched = true;
    } catch (e) {
      if (id === this.#request) this.error = String(e);
    } finally {
      if (id === this.#request) this.busy = false;
    }
  }
}
