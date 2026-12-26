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
export const TIME_ZONES: { value: string; iana: string; label: string; offset: string }[] = [
  { value: "Tokyo Standard Time", iana: "Asia/Tokyo", label: "东京", offset: "+9" },
  { value: "Korea Standard Time", iana: "Asia/Seoul", label: "首尔", offset: "+9" },
  { value: "China Standard Time", iana: "Asia/Shanghai", label: "北京", offset: "+8" },
  { value: "Taipei Standard Time", iana: "Asia/Taipei", label: "台北", offset: "+8" },
  { value: "Singapore Standard Time", iana: "Asia/Singapore", label: "新加坡", offset: "+8" },
  { value: "SE Asia Standard Time", iana: "Asia/Bangkok", label: "曼谷", offset: "+7" },
  { value: "India Standard Time", iana: "Asia/Kolkata", label: "新德里", offset: "+5:30" },
  { value: "Arabian Standard Time", iana: "Asia/Dubai", label: "迪拜", offset: "+4" },
  { value: "Russian Standard Time", iana: "Europe/Moscow", label: "莫斯科", offset: "+3" },
  { value: "W. Europe Standard Time", iana: "Europe/Berlin", label: "柏林", offset: "+1" },
  { value: "Romance Standard Time", iana: "Europe/Paris", label: "巴黎", offset: "+1" },
  { value: "GMT Standard Time", iana: "Europe/London", label: "伦敦", offset: "+0" },
  { value: "UTC", iana: "UTC", label: "协调世界时（UTC）", offset: "" },
  { value: "E. South America Standard Time", iana: "America/Sao_Paulo", label: "圣保罗", offset: "−3" },
  { value: "Eastern Standard Time", iana: "America/New_York", label: "纽约", offset: "−5" },
  { value: "Central Standard Time", iana: "America/Chicago", label: "芝加哥", offset: "−6" },
  { value: "Mountain Standard Time", iana: "America/Denver", label: "丹佛", offset: "−7" },
  { value: "Pacific Standard Time", iana: "America/Los_Angeles", label: "洛杉矶", offset: "−8" },
  { value: "Hawaiian Standard Time", iana: "Pacific/Honolulu", label: "檀香山", offset: "−10" },
  { value: "AUS Eastern Standard Time", iana: "Australia/Sydney", label: "悉尼", offset: "+10" },
  { value: "New Zealand Standard Time", iana: "Pacific/Auckland", label: "奥克兰", offset: "+12" },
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

/** The region a game's encoding implies, as the session derives it. */
export function encodingRegion(codepage: number): Region {
  return codepage === 936 ? "zh-CN" : codepage === 950 ? "zh-TW" : "ja-JP";
}

/** The time zone key a region brings; the others keep the device's zone. */
const REGION_ZONES: Partial<Record<Region, string>> = {
  "ja-JP": "Tokyo Standard Time",
  "zh-CN": "China Standard Time",
  "zh-TW": "Taipei Standard Time",
};

/** The zone a game runs in, or none for the device's. Without a game's code page a followed region is unknown. */
export function gameZone(system: GuestSystem, codepage?: number): (typeof TIME_ZONES)[number] | undefined {
  const region = system.region ?? (codepage === undefined ? undefined : encodingRegion(codepage));
  const key = system.timeZone ?? (region && REGION_ZONES[region]);
  return TIME_ZONES.find((zone) => zone.value === key);
}

/** What is wrong with a variable's name, if a program would not get it as typed. */
export function variableProblem(variables: [string, string][], index: number): "unnamed" | "repeated" | null {
  const nameOf = (pair: [string, string]) => pair[0].trim().toUpperCase();
  const [name, value] = [nameOf(variables[index]!), variables[index]![1]];
  if (!name) return value ? "unnamed" : null;
  return variables.some((pair, i) => i > index && nameOf(pair) === name) ? "repeated" : null;
}

/** A variable with its name typed or pasted; `NAME=value` fills both parts. */
export function namedVariable(text: string, value: string): [string, string] {
  const at = text.indexOf("=");
  return at < 0 ? [text, value] : [text.slice(0, at), text.slice(at + 1) || value];
}

const DAY = 86_400_000;
/** The days the host accepts: back to 1980, or a century ahead. */
export const DATE_OFFSETS = { min: -16_800, max: 36_500 };

/** Midnight UTC of the date it is at `now` in `zone`, the device's by default. */
function midnight(now: Date, zone?: string): number {
  const parts = new Intl.DateTimeFormat("en-US", { timeZone: zone, year: "numeric", month: "numeric", day: "numeric" }).formatToParts(now);
  const part = (type: string) => Number(parts.find((item) => item.type === type)?.value);
  return Date.UTC(part("year"), part("month") - 1, part("day"));
}

/** The `yyyy-mm-dd` a game in `zone` sees with its date moved `offset` days. */
export function offsetDate(offset: number, zone?: string, now = new Date()): string {
  return new Date(midnight(now, zone) + offset * DAY).toISOString().slice(0, 10);
}

/** Days from today in `zone` to a `yyyy-mm-dd`; null when it is no date in range, as while its year is typed. */
export function dateOffset(date: string, zone?: string, now = new Date()): number | null {
  const days = Math.round((Date.parse(date) - midnight(now, zone)) / DAY);
  return days >= DATE_OFFSETS.min && days <= DATE_OFFSETS.max ? days : null;
}
