import type { Novel, Work } from "./host";
import type { Game } from "./types";

/** Where facts about a work come from. A VNDB id is the main key of a work. */
export type Source = "vndb" | "bangumi" | "nextmoe";

/** The story of a work as plain text: no markup, no spoilers. */
export interface Intro {
  text: string;
  source: Source;
  /** Language of the text, for `lang` attributes and line breaking. */
  lang: string;
  /** The page of the work at its source. */
  url: string;
  /** Whom the source credits for the text, such as "From a publisher". */
  credit?: string;
  /** Translated by a machine. */
  machine?: boolean;
}

/** An entry of any source, as a search lists it. */
export interface Candidate extends Omit<Work, "source"> {
  source: Source;
  /** The full VNDB entry, which linking and cover selection need. */
  novel?: Novel;
}

export interface CharacterEntry {
  original: string;
  translated: string;
  gender?: string;
}

export interface CharacterRoster {
  names: CharacterEntry[];
  missed: number;
}

export interface CharacterCatalog {
  source: Source;
  work: string;
}

export type Linked = Pick<Game, "vndb"> & Partial<Pick<Game, "works">>;

interface Catalog {
  name: string;
  host: string;
  about: string;
  page: (id: string) => string;
  account: { description: string; tokenUrl: string | null; lookupNotice?: string };
}

export const SOURCES: Record<Source, Catalog> = {
  vndb: {
    name: "VNDB", host: "vndb.org", about: "作品编号、封面和英文简介", page: (id) => `https://vndb.org/${id}`,
    account: {
      description: "需要 listread 和 listwrite 权限，支持标签、日期、投票和列表备注。",
      tokenUrl: "https://vndb.org/u/tokens",
    },
  },
  nextmoe: {
    name: "NextMoe", host: "api.nextmoe.dev", about: "中文和日文简介", page: (id) => `https://www.kungal.com/galgame/${id}`,
    account: {
      description: "用浏览器授权，支持游玩状态、累计时长、评分和短评。",
      tokenUrl: null,
    },
  },
  bangumi: {
    name: "Bangumi", host: "api.bgm.tv", about: "中文资料", page: (id) => `https://bgm.tv/subject/${id}`,
    account: {
      description: "使用有收藏写入权限的个人令牌，支持收藏状态、评分和吐槽。",
      tokenUrl: "https://next.bgm.tv/demo/access-token",
      lookupNotice: "绑定后，搜索作品、查看条目和查询角色都会使用你的 Bangumi 账号。",
    },
  },
};

/** The setting that allows each source to be asked without a click. */
export const SOURCE_PREF = { vndb: "fetchVndb", nextmoe: "fetchNextmoe", bangumi: "fetchBangumi" } as const;

/** The sources beside VNDB that a player can allow, in lookup order. */
export const OTHER_SOURCES = ["nextmoe", "bangumi"] as const;

/** Default priority across the three metadata sources. */
export const DEFAULT_SOURCE_ORDER: readonly Source[] = ["vndb", "nextmoe", "bangumi"];

/** The player's order of the sources; defaults to VNDB, NextMoe, Bangumi. */
export function sourceOrder(saved: readonly Source[] | null | undefined, _locale = ""): Source[] {
  // Stored settings may be damaged or older than a source.
  const known = Array.isArray(saved) ? saved.filter((source) => DEFAULT_SOURCE_ORDER.includes(source)) : [];
  return [...new Set([...known, ...DEFAULT_SOURCE_ORDER])];
}

/**
 * The sources beside VNDB that may be asked without a click, the preferred
 * first. Allowing VNDB says nothing about them: each needs its own yes.
 */
export function automaticSources(
  prefs: { fetchNextmoe?: boolean; fetchBangumi?: boolean; sourceOrder?: readonly Source[] | null },
): Work["source"][] {
  const order = sourceOrder(prefs.sourceOrder, "");
  return OTHER_SOURCES
    .filter((source) => prefs[SOURCE_PREF[source]] === true)
    .sort((a, b) => order.indexOf(a) - order.indexOf(b));
}

/** What identifies the linked work: VNDB, or another source when VNDB lacks it. */
export function workKey({ vndb, works = [] }: Linked): { source: Source; id: string } | null {
  if (vndb) return { source: "vndb", id: vndb.id };
  // The first is what the player linked. Entries joined to it by identifier
  // may name the VNDB entry when they agree; one matched by title may not.
  const linked = works[0];
  if (!linked) return null;
  const names = (a: Work, b: Work) => b.source === "bangumi" && a.bangumi === b.id;
  const named = new Set(
    works.filter((work) => work === linked || names(work, linked) || names(linked, work)).flatMap((work) => work.vndb ?? []),
  );
  const [id] = named;
  return id && named.size === 1 ? { source: "vndb", id } : { source: linked.source, id: linked.id };
}

/** Verified VNDB visual novel ID (`v<digits>`) when linked directly or unambiguously named by linked works. */
export function vndbId(game: Linked | null | undefined): string | null {
  if (!game) return null;
  const key = workKey(game);
  return key?.source === "vndb" && /^v[1-9]\d*$/.test(key.id) ? key.id : null;
}

/** True when `query` searches by title rather than a catalog ID or URL. */
export function isTitleQuery(source: Source, query: string): boolean {
  const trimmed = query.trim();
  if (!trimmed) return false;
  if (source === "bangumi") {
    return !/^(?:bangumi:)?\d+$|^(?:https?:\/\/)?(?:www\.)?(?:bgm\.tv|bangumi\.tv|chii\.in)\//.test(trimmed);
  }
  if (source === "nextmoe") {
    return !/^(?:nextmoe:)?\d+$|^v[1-9]\d*$|^(?:https?:\/\/)?(?:www\.)?kungal\.com\//.test(trimmed);
  }
  return !/^v[1-9]\d*$|^(?:https?:\/\/)?(?:www\.)?vndb\.org\//.test(trimmed);
}

/** Picks the catalog and work identifier to query when importing character names for `targetLang`. */
export function characterCatalog(
  game: Linked | null | undefined,
  targetLang: string,
  savedOrder?: readonly Source[] | null,
): CharacterCatalog | undefined {
  if (!game) return undefined;
  const vn = vndbId(game);
  if (targetLang.startsWith("en")) {
    return vn ? { source: "vndb", work: vn } : undefined;
  }
  if (targetLang.startsWith("zh")) {
    const order = sourceOrder(savedOrder);
    const linked = [...(game.works ?? [])]
      .filter((entry) => entry.source === "nextmoe" || entry.source === "bangumi")
      .sort((a, b) => order.indexOf(a.source) - order.indexOf(b.source))[0];
    if (linked) return { source: linked.source, work: linked.id };
    if (vn) return { source: "nextmoe", work: vn };
  }
  return undefined;
}

/** What the library shows of the linked work beside its own title, following `sourceOrder`. */
export function workFacts({ vndb, works = [] }: Linked, saved?: readonly Source[] | null) {
  const order = sourceOrder(saved);
  const facts: Array<{
    source: Source;
    developers: { name: string }[];
    released: string | null;
    cover?: string | null | undefined;
    banner?: string | null | undefined;
  }> = [
    ...(vndb ? [{ source: "vndb" as const, developers: vndb.developers, released: vndb.released, cover: vndb.cover }] : []),
    ...works,
  ].sort((a, b) => order.indexOf(a.source) - order.indexOf(b.source));
  const developers = facts.find((fact) => fact.developers.length > 0)?.developers ?? [];
  const banner = facts.find((fact) => fact.banner)?.banner ?? undefined;
  return {
    brand: developers.map((developer) => developer.name).join(" / "),
    year: Number(facts.find((fact) => fact.released)?.released?.slice(0, 4)) || 0,
    cover: facts.find((fact) => fact.cover)?.cover ?? undefined,
    ...(banner ? { banner } : {}),
  };
}

export function fromNovel(novel: Novel): Candidate {
  // VNDB keeps the romanized title first and the original beside it.
  const title = novel.alttitle || novel.title;
  return {
    source: "vndb",
    id: novel.id,
    title,
    translated: novel.title === title ? null : novel.title,
    aliases: novel.aliases,
    released: novel.released,
    developers: novel.developers,
    intros: novel.description ? [{ lang: "en", text: novel.description }] : [],
    image: novel.image,
    vndb: novel.id,
    novel,
  };
}

const CREDIT = /\s*\[((?:[^[\]]*\b)?(?:from|source|translat\w+|edited|adapted|based on|taken|summary by|written by)\b[^[\]]*)\]\s*$/i;

/** Text of a source without its markup; paragraphs stay apart by an empty line. */
export function plainText(raw: string): { text: string; credit?: string } {
  let text = raw
    .replace(/\r\n?/g, "\n")
    .replace(/<br\s*\/?>/gi, "\n")
    // An unclosed spoiler hides the rest: showing it would be worse.
    .replace(/\[(spoiler|mask)\][\s\S]*?(?:\[\/\1\]|$)/gi, "")
    .replace(/\|\|[^|\n]+\|\||>![\s\S]*?!</g, "")
    .replace(/!\[[^\]\n]*\]\([^)\n]*\)|\[img[^\]]*\][\s\S]*?\[\/img\]/gi, "")
    .replace(/\[([^\]\n]+)\]\([^)\n]*\)/g, "$1")
    .replace(/\[\/?(?:url|b|i|u|s|raw|code|quote|size|color|center|left|right)(?:=[^\]]*)?\]/gi, "")
    .replace(/<\/?[a-z][^>\n]*>/gi, "")
    .replace(/https?:\/\/[^\s\])）」]+/g, "")
    .replace(/\\\n/g, "\n")
    .replace(/\\([\\`*_{}[\]()#+\-.!|~>])/g, "$1")
    .replace(/(\*\*|__)(?=\S)([\s\S]*?\S)\1/g, "$2")
    .replace(/^#{1,6}\s+/gm, "")
    .replace(/[ \t\u3000]+$|^[ \t\u3000]+/gm, "")
    .replace(/\n{3,}/g, "\n\n")
    .trim();
  const credit = text.match(CREDIT);
  if (credit) text = text.slice(0, credit.index).trimEnd();
  return credit ? { text, credit: credit[1]!.trim() } : { text };
}

/** Lower comes first: languages a reader of the launcher's language can use. */
function languageRank(lang: string, locale: string): number {
  const base = lang.toLowerCase();
  const order = locale === "zh" ? ["zh", "en", "ja"] : locale === "ja" ? ["ja", "en", "zh"] : ["en", "ja", "zh"];
  const rank = order.findIndex((name) => base === name || base.startsWith(`${name}-`));
  if (rank < 0) return 9;
  return rank * 2 + (/^zh-(hant|tw|hk)/.test(base) ? 1 : 0);
}

/**
 * All introductions of the linked work, the most suitable first. The order of
 * the sources decides between texts the player can read equally well.
 */
export function introductions({ vndb, works = [] }: Linked, locale: string, saved?: readonly Source[] | null): Intro[] {
  const order = sourceOrder(saved, locale);
  const entries: Candidate[] = [...(vndb ? [fromNovel(vndb)] : []), ...works];
  return entries
    .flatMap((entry) =>
      entry.intros.map(({ lang, text, machine }): Intro => ({
        ...plainText(text),
        source: entry.source,
        lang,
        url: SOURCES[entry.source].page(entry.id),
        ...(machine ? { machine } : {}),
      })),
    )
    .filter((intro) => intro.text)
    .sort(
      (a, b) =>
        languageRank(a.lang, locale) - languageRank(b.lang, locale) ||
        Number(!!a.machine) - Number(!!b.machine) ||
        order.indexOf(a.source) - order.indexOf(b.source),
    );
}

/** Stable identifier for one introduction entry across refreshes. */
export function introKey(intro: Pick<Intro, "source" | "lang">): string {
  return `${intro.source}:${intro.lang}`;
}

/** Picks the user's remembered introduction when still available, else the default first. */
export function pickIntro(list: readonly Intro[], preferred?: string | null): Intro | null {
  if (!list.length) return null;
  if (preferred) {
    const exact = list.find((intro) => introKey(intro) === preferred);
    if (exact) return exact;
    const bySource = list.find((intro) => intro.source === preferred);
    if (bySource) return bySource;
  }
  return list[0] ?? null;
}

/** The introduction that suits the launcher's language best; null without one. */
export function gameIntro(game: Linked, locale: string, saved?: readonly Source[] | null, preferred?: string | null): Intro | null {
  return pickIntro(introductions(game, locale, saved), preferred);
}
