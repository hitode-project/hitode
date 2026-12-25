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

/** Explains a catalog command's error. The host's own text is for diagnosis. */
export function explainMetadata(error: unknown): string {
  const text = String(error);
  const [, source, problem] = /^(VNDB|NextMoe|Bangumi) (unreachable|rate limit|unavailable: )/.exec(text) ?? [];
  if (problem === "unreachable") return t("连不上 {0}，请检查网络后重试。", source);
  if (problem === "rate limit") return t("{0} 请求过于频繁，请稍后再试。", source);
  if (problem || /^Invalid \w+ (?:result|work|roster|reference)$/.test(text)) return t("资料来源暂时无法使用，请稍后重试。");
  if (/^(?:Enter a title|Use a VNDB|Invalid VNDB link|Invalid Bangumi subject|Select a )/.test(text))
    return t("请输入作品名称，或所选来源的作品 ID、链接。");
  if (text.endsWith("has no such record")) return t("没有找到作品");
  if (text.startsWith("Cover download failed")) return t("封面下载失败，请检查网络后重试。");
  if (text.startsWith("Cover changed")) return t("封面已更新，请重新选择。");
  if (/cover|image host/i.test(text)) return t("这张封面无法使用，请换一张。");
  return text;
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
      if (id === this.#request) this.error = explainMetadata(e);
    } finally {
      if (id === this.#request) this.busy = false;
    }
  }
}
