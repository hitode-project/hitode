import { t } from "./i18n.svelte";
import type { Game } from "./types";

// Play statistics as pure functions of the library. The host keeps seconds
// played per local day for good (`Game.history`); the browser preview fakes
// the days before its 30-day window instead.

export type StatsRange = "week" | "month" | "year";

export const STATS_RANGES: { value: StatsRange; label: string }[] = [
  { value: "week", get label() { return t("周"); } },
  { value: "month", get label() { return t("月"); } },
  { value: "year", get label() { return t("年"); } },
];

/** One game's minutes per calendar day, oldest first; the last entry is today. */
export interface PlayLog {
  game: Game;
  days: number[];
}

/** One chart column. */
export interface StatsBucket {
  /** Full label for the readout and screen readers: "10月12日 周一", "3月". */
  label: string;
  /** Axis label: "10/12", "周一", "3月". */
  short: string;
  hours: number;
}

interface RankValues {
  title: string;
  hours: number;
  /** Bar length relative to the top game, 0–100. */
  width: number;
}

export type RankedGame = RankValues & { game: Game };
export type StatsRankRow = RankedGame | (RankValues & { game: null; games: RankedGame[] });

export interface StatsScale {
  max: number;
  step: number;
  ticks: { value: number; label: string }[];
}

export interface RangeStats {
  heroLabel: string;
  totalHours: number;
  delta: string;
  chartTitle: string;
  buckets: StatsBucket[];
  scale: StatsScale;
  /** Label every n-th column, counted back from the newest. */
  labelEvery: number;
  rank: StatsRankRow[];
}

const DAY = 86_400_000;
const WEEKDAYS = ["日", "一", "二", "三", "四", "五", "六"];
/** Rows the ranking shows before folding the rest into one. */
const RANK_LIMIT = 5;

/** Calendar date `ago` days before `today` (local time, safe across DST). */
function dayBefore(today: Date, ago: number): Date {
  return new Date(today.getFullYear(), today.getMonth(), today.getDate() - ago);
}

const sum = (list: number[]) => list.reduce((a, b) => a + b, 0);

/** Sum of `days` over the `count` days ending `endAgo` days before today. */
function sumWindow(days: number[], endAgo: number, count: number): number {
  const end = days.length - endAgo;
  let total = 0;
  for (let i = Math.max(0, end - count); i < end; i++) total += days[i]!;
  return total;
}

/** Minutes in each month of `year` up to and including `lastMonth`; dates after `until` are excluded. */
function monthly(days: number[], today: Date, year: number, lastMonth: number, until: Date): number[] {
  const out = Array.from({ length: lastMonth + 1 }, () => 0);
  for (let i = 0; i < days.length; i++) {
    const minutes = days[i] ?? 0;
    if (!minutes) continue;
    const d = dayBefore(today, days.length - 1 - i);
    if (d.getFullYear() !== year || d > until || d.getMonth() > lastMonth) continue;
    out[d.getMonth()] = (out[d.getMonth()] ?? 0) + minutes;
  }
  return out;
}

/** A y-axis with at most five steps of a round size covering `max` hours. */
export function niceScale(max: number): StatsScale {
  const steps = [0.5, 1, 2, 5, 10, 20, 25, 50, 100, 200, 250, 500, 1000];
  const step = steps.find((s) => s * 5 >= max) ?? Math.ceil(max / 5000) * 1000;
  const top = Math.max(step, Math.ceil(max / step - 1e-9) * step);
  const ticks = [];
  for (let v = 0; v <= top + 1e-9; v += step) ticks.push({ value: v, label: step < 1 ? v.toFixed(1) : String(Math.round(v)) });
  return { max: top, step, ticks };
}

/** Per-game hours in the period, ranked; the tail folds into "其他 N 部". */
function rank(entries: { game: Game; minutes: number }[]): StatsRankRow[] {
  const played = entries.filter((e) => e.minutes > 0).sort((a, b) => b.minutes - a.minutes);
  const top = played[0]?.minutes ?? 0;
  const values = (title: string, minutes: number): RankValues => ({
    title,
    hours: minutes / 60,
    width: top > 0 ? Math.min(100, (minutes / top) * 100) : 0,
  });
  const games = played.map(({ game, minutes }) => ({ game, ...values(game.title, minutes) }));
  if (games.length <= RANK_LIMIT + 1) return games;

  const rest = games.slice(RANK_LIMIT);
  const minutes = sum(played.slice(RANK_LIMIT).map((entry) => entry.minutes));
  return [
    ...games.slice(0, RANK_LIMIT),
    { game: null, games: rest, ...values(t("其他 {0} 部", rest.length), minutes) },
  ];
}

function compare(diffHours: number, period: string): string {
  if (Math.abs(diffHours) < 0.05) return t("与{0}持平", period);
  return t("比{0}{1} {2} 小时", period, diffHours > 0 ? t("多") : t("少"), Math.abs(diffHours).toFixed(1));
}

/** Everything the statistics screen shows for one range. */
export function rangeStats(logs: PlayLog[], range: StatsRange, today: Date): RangeStats {
  // Weekly and monthly comparisons only need two periods. Accumulate
  // backwards from today without copying and padding each game's history.
  const limit = range === "week" ? 14 : range === "month" ? 60 : Infinity;
  const len = logs.reduce((n, log) => Math.max(n, Math.min(limit, log.days.length)), 0);
  const total = Array<number>(len).fill(0);
  for (const { days } of logs) {
    const offset = len - days.length;
    for (let i = Math.max(0, -offset); i < days.length; i++) total[i + offset]! += days[i] ?? 0;
  }

  if (range === "year") {
    const year = today.getFullYear();
    const month = today.getMonth();
    // Count local calendar days once for the whole ranking, including leap
    // days. Dividing elapsed milliseconds by 24 hours would fail across DST.
    let yearDays = 0;
    while (yearDays < len && dayBefore(today, yearDays).getFullYear() === year) yearDays++;
    const minutes = monthly(total, today, year, month, today);
    const sameDayLastYear = new Date(year - 1, month, today.getDate());
    const lastYear = sum(monthly(total, today, year - 1, month, sameDayLastYear));
    const buckets = minutes.map((m, i) => ({ label: t("{0}月", i + 1), short: t("{0}月", i + 1), hours: m / 60 }));
    return {
      heroLabel: t("今年"),
      totalHours: sum(minutes) / 60,
      delta: lastYear > 0 ? t("去年同期 {0} 小时", (lastYear / 60).toFixed(1)) : t("去年同期没有游玩记录"),
      chartTitle: t("每月游玩时长"),
      buckets,
      scale: niceScale(Math.max(0, ...buckets.map((b) => b.hours))),
      labelEvery: 1,
      rank: rank(logs.map((l) => ({ game: l.game, minutes: sumWindow(l.days, 0, yearDays) }))),
    };
  }

  const count = range === "week" ? 7 : 30;
  const buckets = total.slice(-count).map((m, i, list) => {
    const d = dayBefore(today, list.length - 1 - i);
    const weekday = t("周{0}", t(WEEKDAYS[d.getDay()]!) ?? "");
    return {
      label: t("{0}月{1}日 {2}", d.getMonth() + 1, d.getDate(), weekday),
      short: range === "week" ? weekday : `${d.getMonth() + 1}/${d.getDate()}`,
      hours: m / 60,
    };
  });
  const current = sumWindow(total, 0, count) / 60;
  const previous = sumWindow(total, count, count) / 60;
  return {
    heroLabel: t("近 {0} 天", count),
    totalHours: current,
    delta: compare(current - previous, t("前 {0} 天", count)),
    chartTitle: t("每日游玩时长"),
    buckets,
    scale: niceScale(Math.max(0, ...buckets.map((b) => b.hours))),
    labelEvery: range === "week" ? 1 : 7,
    rank: rank(logs.map((l) => ({ game: l.game, minutes: sumWindow(l.days, 0, count) }))),
  };
}

/** The column to show first: the newest one with any play, else the newest. */
export function defaultBucket(buckets: StatsBucket[]): number {
  for (let i = buckets.length - 1; i >= 0; i--) if ((buckets[i]?.hours ?? 0) > 0) return i;
  return buckets.length - 1;
}

/** Play logs for the library: older days (from `older`) followed by `Game.daily`. */
export function playLogs(games: Game[], now: number, older: (game: Game, now: number) => number[] = historyOlderDays): PlayLog[] {
  // Map stored days to slots once. Looking up 700 missing properties per
  // reactive history object used to create dependencies on all of them.
  if (older !== historyOlderDays) return games.map((game) => ({ game, days: [...older(game, now), ...game.daily] }));
  const windows = new Map<number, Map<string, number[]>>();
  return games.map((game) => {
    const from = game.daily.length;
    let slots = windows.get(from);
    if (!slots) {
      slots = new Map();
      for (let i = 0; i < HISTORY_DAYS; i++) {
        const key = localDay(now, from + HISTORY_DAYS - 1 - i);
        // A timezone can skip an entire local date.
        const existing = slots.get(key);
        if (existing) existing.push(i);
        else slots.set(key, [i]);
      }
      windows.set(from, slots);
    }
    const days = Array<number>(HISTORY_DAYS).fill(0);
    for (const [day, seconds] of Object.entries(game.history)) {
      const positions = slots.get(day);
      if (positions) for (const index of positions) days[index] = Math.round(seconds / 60);
    }
    days.push(...game.daily);
    return { game, days };
  });
}

// ---- History before the 30-day window ------------------------------------

/** Days of fake history before `Game.daily`: back past January 1 of last year. */
const HISTORY_DAYS = 700;

/** Local "YYYY-MM-DD" of the day `ago` days before the one containing `now`. */
function localDay(now: number, ago: number): string {
  const d = new Date(now);
  const day = new Date(d.getFullYear(), d.getMonth(), d.getDate() - ago);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${day.getFullYear()}-${pad(day.getMonth() + 1)}-${pad(day.getDate())}`;
}

/**
 * Minutes played on `count` local days, oldest first, ending `from` days
 * before today, from the host's seconds per "YYYY-MM-DD".
 */
export function dayWindow(now: number, from: number, count: number) {
  const keys = Array.from({ length: count }, (_, i) => localDay(now, from + count - 1 - i));
  return (daily: Record<string, number>) => keys.map((key) => Math.round((daily[key] ?? 0) / 60));
}

export function minutesByDay(daily: Record<string, number>, now: number, from: number, count: number): number[] {
  return dayWindow(now, from, count)(daily);
}

/** The days before the 30-day window from the host's per-day record. */
export function historyOlderDays(game: Game, now: number): number[] {
  return minutesByDay(game.history, now, game.daily.length, HISTORY_DAYS);
}

/**
 * Deterministic fake minutes per day before the 30-day window: `playMinutes`
 * more, at about the window's pace (40 minutes a day on average), over the
 * days leading up to the last-played day or the window, whichever is older.
 */
export function fakeOlderDays(game: Game, now: number): number[] {
  const out = Array.from({ length: HISTORY_DAYS }, () => 0);
  if (game.lastPlayed === null || game.playMinutes <= 0) return out;

  let seed = [...game.id].reduce((a, c) => a * 31 + c.charCodeAt(0), 7) % 233280;
  const rnd = () => {
    seed = (seed * 9301 + 49297) % 233280;
    return seed / 233280;
  };
  const days = out.length;
  const recent = game.daily.length;
  const lastAgo = Math.max(recent, Math.round((now - game.lastPlayed) / DAY));
  /** Index in `out` of the day `ago` days before today. */
  const at = (ago: number) => days - 1 - (ago - recent);
  const span = Math.max(3, Math.round(game.playMinutes / 40));
  const weights = out.map(() => 0);
  for (let k = 0; k < span && at(lastAgo + k) >= 0; k++) {
    if (k === 0 || rnd() < 0.45) weights[at(lastAgo + k)] = 0.3 + rnd();
  }
  const total = sum(weights);
  let left = game.playMinutes;
  weights.forEach((w, i) => {
    if (!w) return;
    const minutes = Math.min(left, Math.round((w / total) * game.playMinutes));
    out[i] = minutes;
    left -= minutes;
  });
  // Rounding leftovers go to the last-played day.
  if (left > 0 && at(lastAgo) >= 0) out[at(lastAgo)] = (out[at(lastAgo)] ?? 0) + left;
  return out;
}

/** Bars of a per-day trend `height` px tall; the longest day, and at least three hours, fills it. */
export function trendBars(daily: number[], height: number): { h: number; on: boolean }[] {
  const top = Math.max(180, ...daily);
  return daily.map((minutes) => ({ h: minutes ? Math.max(4, Math.round((minutes / top) * height)) : 2, on: minutes > 0 }));
}
