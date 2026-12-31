import type { Game, PlayabilityFilter } from "./types";

// Library order and grid density as pure functions; the library screens own
// the pointer handling (card-drag.ts) and the animation (reflow.ts).

/** "custom" is the order of the host library (HOST-LIB-10); the others sort it. */
export type LibrarySort = "custom" | "recent" | "title" | "brand" | "year";

const WEEK = 7 * 24 * 60 * 60 * 1000;

/** Keep library order and report when the rolling week changes next. */
export function recentGames<T extends Pick<Game, "lastPlayed">>(games: readonly T[], now: number) {
  let nextChange = Infinity;
  const items = games.filter(({ lastPlayed }) => {
    if (lastPlayed === null || lastPlayed <= now - WEEK) return false;
    if (lastPlayed > now) {
      nextChange = Math.min(nextChange, lastPlayed);
      return false;
    }
    nextChange = Math.min(nextChange, lastPlayed + WEEK);
    return true;
  });
  return { items, nextChange };
}

/** The last active game is independent of the visible category and sort. */
export function lastPlayedGame<T extends Pick<Game, "lastPlayed">>(games: readonly T[]): T | undefined {
  let latest: T | undefined;
  for (const game of games) {
    if (game.lastPlayed !== null && game.lastPlayed > (latest?.lastPlayed ?? -Infinity)) latest = game;
  }
  return latest;
}

/** Keep the fields separate: a query cannot span a title and its brand. */
export function searchTerms({ title, brand, vndb, works }: Pick<Game, "title" | "brand" | "vndb" | "works">): string[] {
  const terms = [title.toLowerCase(), brand.toLowerCase()];
  if (vndb) {
    if (vndb.title) terms.push(vndb.title.toLowerCase());
    if (vndb.alttitle) terms.push(vndb.alttitle.toLowerCase());
    for (const name of vndb.aliases ?? []) if (name) terms.push(name.toLowerCase());
  }
  for (const work of works ?? []) {
    for (const name of [work.title, work.translated, ...work.aliases]) if (name) terms.push(name.toLowerCase());
  }
  return terms;
}

let collator: Intl.Collator | undefined;

/** The games in display order. Ties keep the custom order. */
export function sortGames(games: readonly Game[], sort: LibrarySort): Game[] {
  const list = [...games];
  if (sort === "recent") list.sort((a, b) => (b.lastPlayed ?? -1) - (a.lastPlayed ?? -1));
  if (sort === "title" || sort === "brand") {
    const { compare } = collator ??= new Intl.Collator("ja");
    list.sort((a, b) => (sort === "brand" && compare(a.brand, b.brand)) || compare(a.title, b.title));
  }
  if (sort === "year") list.sort((a, b) => b.year - a.year);
  return list;
}

/** Filter items by playability using the caller's playability predicate. */
export function filterByPlayability<T>(
  games: readonly T[],
  mode: PlayabilityFilter,
  isPlayable: (game: T) => boolean,
): T[] {
  if (mode === "all") return [...games];
  const want = mode === "playable";
  return games.filter((game) => isPlayable(game) === want);
}

/** Count total, playable and unplayable items in a pre-filtered list. */
export function countPlayability<T>(
  games: readonly T[],
  isPlayable: (game: T) => boolean,
): { all: number; playable: number; unplayable: number } {
  let playable = 0;
  for (const game of games) {
    if (isPlayable(game)) playable++;
  }
  return { all: games.length, playable, unplayable: games.length - playable };
}

/** `ids` with `id` moved to `index`. */
export function moveTo(ids: readonly string[], id: string, index: number): string[] {
  const rest = ids.filter((other) => other !== id);
  rest.splice(Math.max(0, Math.min(index, rest.length)), 0, id);
  return rest;
}

/**
 * The full order after `id` moved within `visible`, a filtered part of
 * `order`: it lands before the game that now follows it on screen, or after
 * the one before it when it ends the list. Hidden games keep their places.
 */
export function placeAmong(order: readonly string[], visible: readonly string[], id: string): string[] {
  const at = visible.indexOf(id);
  const rest = order.filter((other) => other !== id);
  const next = visible[at + 1];
  const prev = visible[at - 1];
  const index = next !== undefined ? rest.indexOf(next) : prev !== undefined ? rest.indexOf(prev) + 1 : rest.length;
  rest.splice(index, 0, id);
  return rest;
}

/** Columns of an `auto-fill, minmax(card, 1fr)` grid. */
export function columnsFor(width: number, card: number, gap: number): number {
  return Math.max(1, Math.floor((width + gap) / (card + gap)));
}

/** The card width that fills `width` with exactly `columns`. */
export function cardFor(columns: number, width: number, gap: number): number {
  return Math.floor((width - (columns - 1) * gap) / columns);
}

/** Column counts whose cards stay between `min` and `max` px wide, fewest first. */
export function columnChoices(width: number, gap: number, min: number, max: number): number[] {
  const choices: number[] = [];
  for (let n = 1; cardFor(n, width, gap) >= min; n++) {
    if (cardFor(n, width, gap) <= max) choices.push(n);
  }
  return choices;
}

export interface CoverSlot {
  row: number;
  column: number;
  span: number;
}

/**
 * Match grid-auto-flow: row dense for one- and two-column covers. A skipped
 * cell can only be at the end of a row. Later singles take these in order,
 * without mutating the library order (HOST-LIB-10).
 *
 * With a moving card, return its possible positions at every insertion
 * index. Each position depends only on the prefix of the other cards.
 */
export function coverSlots(wide: readonly boolean[], columns: number, moving?: number): CoverSlot[] {
  const holes: number[] = [];
  let next = 0;
  let cursor = 0;
  function position(double: boolean, consume: boolean): CoverSlot {
    const span = double && columns > 1 ? 2 : 1;
    let cell = cursor;
    if (span === 1 && next < holes.length) {
      cell = holes[next]!;
      if (consume) next++;
    } else {
      if (span === 2 && cell % columns === columns - 1) {
        if (consume) holes.push(cell);
        cell++;
      }
      if (consume) cursor = cell + span;
    }
    return { row: Math.floor(cell / columns), column: cell % columns, span };
  }
  if (moving === undefined) return wide.map((double) => position(double, true));
  const slots: CoverSlot[] = [];
  for (const [i, double] of wide.entries()) {
    if (i === moving) continue;
    slots.push(position(wide[moving]!, false));
    position(double, true);
  }
  slots.push(position(wide[moving]!, false));
  return slots;
}

/** Horizontal arrows follow reading order. Vertical arrows prefer the nearest column. */
export function arrowIndex(slots: CoverSlot[], index: number, key: string): number {
  const current = slots[index];
  if (!current) return index;
  const horizontal = key === "ArrowLeft" || key === "ArrowRight";
  const sign = key === "ArrowLeft" || key === "ArrowUp" ? -1 : 1;
  let best = index;
  let bestRows = Infinity;
  let bestOffset = Infinity;
  for (const [i, slot] of slots.entries()) {
    const rows = (slot.row - current.row) * sign;
    const dx = (slot.column - current.column) * sign;
    if (rows < 0 || (rows === 0 && (!horizontal || dx <= 0))) continue;
    const offset = horizontal ? dx : Math.max(0, slot.column - current.column, current.column - slot.column - slot.span + 1);
    if (rows < bestRows || (rows === bestRows && offset < bestOffset)) {
      [best, bestRows, bestOffset] = [i, rows, offset];
    }
  }
  return best;
}
