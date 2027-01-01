import { syncTables } from "./glossary.ts";
import type { Cleanup, SubtitleOptions } from "./subtitles";
import type { Vocabulary } from "./translation";

type Tables = Record<string, Vocabulary>;
interface Setup {
  subtitles?: SubtitleOptions;
  vocabulary?: Tables;
}

export interface SharedSubtitles {
  code: string;
  sources: string[];
  clean: Cleanup[];
  vocabulary: Tables;
  global: Tables;
}

/** HOST-SAVE-8. Missing preferences, including games never opened here, use the default. */
export function sharesSubtitles(enabled: boolean, options?: SubtitleOptions) {
  return enabled && options?.sync !== false;
}

/** Allow only portable settings. Never spread the subscription or translation profile. */
export function sharedSettings(setup?: Setup) {
  if (!sharesSubtitles(true, setup?.subtitles)) return null;
  const { code = "", sources = [], clean = [] } = setup?.subtitles ?? {};
  return { code, sources, clean, vocabulary: setup?.vocabulary ?? {} };
}

export function subtitlePreferences(
  enabled: boolean, ids: Iterable<string>, setups: ReadonlyMap<string, Setup>, global: () => Tables,
) {
  const games = new Map<string, Omit<SharedSubtitles, "global">>();
  if (enabled) {
    for (const id of ids) {
      const shared = sharedSettings(setups.get(id));
      if (shared) games.set(id, shared);
    }
  }
  return { games: Object.fromEntries(games), global: games.size ? global() : {} };
}

function mergeTables(local: Tables, incoming: Tables, global: boolean) {
  for (const [key, table] of Object.entries(incoming)) {
    if (global && !key.startsWith("lang:")) continue;
    const previous = Object.hasOwn(local, key) ? local[key] : undefined;
    const value = previous ? syncTables(previous, table) : table;
    if (value !== previous) {
      // Language names can be arbitrary object property names.
      Object.defineProperty(local, key, { value, enumerable: true, configurable: true, writable: true });
    }
  }
}

/** Merge into fresh local copies. A different manual hook cannot share source hints. */
export function mergeSubtitles(setup: Setup, global: Tables, incoming: SharedSubtitles[]) {
  const options = setup.subtitles ??= {};
  for (const other of incoming) {
    if (options.code === undefined && !options.sources?.length && other.code) options.code = other.code;
    if ((options.code ?? "") === other.code && !options.sources && other.sources.length) options.sources = other.sources;
    if (!options.clean && other.clean.length) options.clean = other.clean;
    if (Object.keys(other.vocabulary).length) mergeTables(setup.vocabulary ??= {}, other.vocabulary, false);
    mergeTables(global, other.global, true);
  }
}
