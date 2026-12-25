import { call, inTauri } from "./bridge";
import { searchNovels } from "./cover-art";
import { previewEnrich, previewWorks } from "./fake-import";
import type { LibraryGame, Work } from "./host";
import { t } from "./i18n.svelte";
import { library } from "./library.svelte";
import { SOURCES, automaticSources, fromNovel, workFacts, type Candidate, type Source } from "./metadata";
import { prefs } from "./prefs.svelte";
import type { Game } from "./types";

// Searches and links works at any source. The browser preview changes its
// sample library in memory and asks nobody.

export interface CandidatePage { results: Candidate[]; more: boolean }

/** Looks a name, id or link up at one source, which the caller names on screen. */
export async function searchWorks(source: Source, query: string, page = 1): Promise<CandidatePage> {
  if (source === "vndb") {
    const found = await searchNovels(query, page);
    return { results: found.results.map(fromNovel), more: found.more };
  }
  if (!inTauri) return { results: previewWorks(source, query), more: false };
  return call<{ results: Work[]; more: boolean }>("metadata_search", { source, query, page }, { results: [], more: false });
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
    put(await call<LibraryGame | null>(
      "metadata_apply",
      { id, source: work.source, work: work.id, title, quality: prefs.coverQuality },
      null,
    ));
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
        failures.push(`${SOURCES[source].name}: ${error instanceof Error ? error.message : String(error)}`);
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
export async function fillFromNextmoe(): Promise<number> {
  if (inTauri) {
    const changed = await call<LibraryGame[]>("metadata_fill", { quality: prefs.coverQuality }, []);
    if (changed.length) await library.refresh();
    return changed.length;
  }
  const games = library.games.filter(lacksNextmoe);
  for (const game of games) await enrich(game.id, ["nextmoe"]);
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
export async function unlink(id: string, source: Work["source"] | null = null): Promise<void> {
  if (inTauri) {
    put(await call<LibraryGame | null>("metadata_unlink", { id, source }, null));
    return;
  }
  const game = library.get(id);
  if (!game) return;
  if (!source) game.vndb = null;
  game.works = source ? (game.works ?? []).filter((work) => work.source !== source) : [];
  refreshPreview(game);
}
