import type { GuestSystem, Region, ReportedSystem, Tuning, WindowsVersion } from "./report.ts";

// Advanced settings come in layers: the defaults, the global choices and one
// game's. A layer keeps only what it changes; null and [] are choices too.

export const TUNING_DEFAULTS: Required<Tuning> = {
  interpreter: false,
  speed: false,
  no_code_cache: false,
  no_tiering: false,
  no_region_linking: false,
  sync_compilation: false,
  no_row_batching: false,
  row_workers: null,
  no_time_skip: false,
  d3d9_sm3: false,
  no_audio: false,
  codec: "native",
};

export const SYSTEM_DEFAULTS: Required<GuestSystem> = {
  region: null,
  timeZone: null,
  windows: "win10",
  dateOffsetDays: 0,
  variables: [],
  soundBank: null,
};

export const REGIONS: { value: Region; label: string }[] = [
  { value: "ja-JP", label: "日文" },
  { value: "zh-CN", label: "简体中文" },
  { value: "zh-TW", label: "繁体中文" },
  { value: "en-US", label: "英文" },
];

export const WINDOWS: { value: WindowsVersion; label: string }[] = [
  { value: "win10", label: "Windows 10" },
  { value: "win7", label: "Windows 7" },
  { value: "winxp", label: "Windows XP" },
  { value: "win2000", label: "Windows 2000" },
  { value: "win98", label: "Windows 98" },
];

/** Windows' `Time Zones` keys, with their offset outside daylight saving. */
export const TIME_ZONES: { value: string; label: string; offset: string }[] = [
  { value: "Tokyo Standard Time", label: "东京", offset: "+9" },
  { value: "Korea Standard Time", label: "首尔", offset: "+9" },
  { value: "China Standard Time", label: "北京", offset: "+8" },
  { value: "Taipei Standard Time", label: "台北", offset: "+8" },
  { value: "Singapore Standard Time", label: "新加坡", offset: "+8" },
  { value: "SE Asia Standard Time", label: "曼谷", offset: "+7" },
  { value: "India Standard Time", label: "新德里", offset: "+5:30" },
  { value: "Arabian Standard Time", label: "迪拜", offset: "+4" },
  { value: "Russian Standard Time", label: "莫斯科", offset: "+3" },
  { value: "W. Europe Standard Time", label: "柏林", offset: "+1" },
  { value: "Romance Standard Time", label: "巴黎", offset: "+1" },
  { value: "GMT Standard Time", label: "伦敦", offset: "+0" },
  { value: "UTC", label: "协调世界时", offset: "" },
  { value: "E. South America Standard Time", label: "圣保罗", offset: "−3" },
  { value: "Eastern Standard Time", label: "纽约", offset: "−5" },
  { value: "Central Standard Time", label: "芝加哥", offset: "−6" },
  { value: "Mountain Standard Time", label: "丹佛", offset: "−7" },
  { value: "Pacific Standard Time", label: "洛杉矶", offset: "−8" },
  { value: "Hawaiian Standard Time", label: "檀香山", offset: "−10" },
  { value: "AUS Eastern Standard Time", label: "悉尼", offset: "+10" },
  { value: "New Zealand Standard Time", label: "奥克兰", offset: "+12" },
];

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

/** `layer` with `key` set, or without it when `value` is what lies below. */
export function choose<T extends object, K extends keyof T>(layer: Partial<T>, below: T, key: K, value: T[K]): Partial<T> {
  const next = { ...layer };
  if (same(value, below[key])) delete next[key];
  else next[key] = value;
  return next;
}

/** What `values` changes from `defaults`, which is all the host needs. */
export function changed<T extends object>(values: T, defaults: T): Partial<T> {
  const entries = Object.entries(values).filter(([key, value]) => !same(value, defaults[key as keyof T]));
  return Object.fromEntries(entries) as Partial<T>;
}

/** Variables a program can be given; Windows compares names without case. */
function usable(variables: [string, string][]): [string, string][] {
  const byName = new Map<string, [string, string]>();
  for (const [name, value] of variables) {
    const trimmed = name.trim();
    if (trimmed && !trimmed.includes("=")) byName.set(trimmed.toUpperCase(), [trimmed, value]);
  }
  return [...byName.values()];
}

/** The choices one game runs with; its variables add to the global ones. */
export function resolveSystem(global: GuestSystem, game: GuestSystem = {}): Required<GuestSystem> {
  return {
    ...SYSTEM_DEFAULTS,
    ...global,
    ...game,
    variables: usable([...(global.variables ?? []), ...(game.variables ?? [])]),
  };
}

export function resolveTuning(global: Tuning, game: Tuning = {}): Required<Tuning> {
  return { ...TUNING_DEFAULTS, ...global, ...game };
}

/** What a report says of the choices: no variable, time zone or file names. */
export function reportedSystem(system: GuestSystem): ReportedSystem {
  return {
    ...(system.region ? { region: system.region } : {}),
    ...(system.timeZone ? { time_zone: system.timeZone === "host" ? "host" : "named" } : {}),
    ...(system.windows ? { windows: system.windows } : {}),
    date_offset_days: system.dateOffsetDays ?? 0,
    variables: system.variables?.length ?? 0,
    sound_bank: !!system.soundBank,
  };
}

const DAY = 86_400_000;
export const MAX_DATE_OFFSET = 36_500;
const midnight = (date: Date) => Date.UTC(date.getFullYear(), date.getMonth(), date.getDate());

/** The `yyyy-mm-dd` a game sees `offset` days from `today`. */
export function offsetDate(offset: number, today = new Date()): string {
  return new Date(midnight(today) + offset * DAY).toISOString().slice(0, 10);
}

/** Days from `today` to a `yyyy-mm-dd`, or 0 when it is no date in range. */
export function dateOffset(date: string, today = new Date()): number {
  const days = Math.round((Date.parse(date) - midnight(today)) / DAY);
  return Math.abs(days) <= MAX_DATE_OFFSET ? days : 0;
}
