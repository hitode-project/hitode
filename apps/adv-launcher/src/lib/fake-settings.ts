import { writable } from "svelte/store";
import { call, commandQueue } from "./bridge";
import { globalTables, mergeTables, saveGlobal } from "./glossary";
import { fontFileList, type FontFile } from "./font-setup";
import { prefs, savePrefs, type FastForward, type Filter } from "./prefs.svelte";
import { resolveSystem } from "./advanced";
import type { GuestSystem, Tuning } from "./report";
import type { Vocabulary } from "./translation";
import type { Cleanup, SubtitleOptions } from "./subtitles";

// Persisted per-game settings and browser-only library maintenance fixtures.

export const APP_VERSION = "0.3.4";
export const DATA_DIR = "~/Library/Application Support/org.hitode.launcher";

export interface LibraryRoot {
  id: string;
  path: string;
  /** Folder levels searched for games; null for a disk that is not connected. */
  depth: number | null;
}

export const fakeRoots: LibraryRoot[] = [
  { id: "games", path: "~/Games", depth: 2 },
  { id: "adv", path: "~/ADV", depth: 1 },
  { id: "ext", path: "/Volumes/外置硬盘/Games", depth: null },
];

export interface SentReport {
  id: string;
  gameId: string;
  date: string;
  kind: string;
}

export const fakeReports: SentReport[] = [
  { id: "r1", gameId: "g1", date: "10 月 3 日", kind: "无法启动" },
  { id: "r2", gameId: "g2", date: "9 月 21 日", kind: "性能问题" },
];

/** What every report sends; mirrors the report screen's list. */
export const reportContents: { label: string; note: string }[] = [
  { label: "程序指纹", note: "主程序的 sha256 与大小" },
  { label: "版本", note: "hitode 版本与构建号" },
  { label: "平台", note: "系统与处理器架构" },
  { label: "编码", note: "游戏使用的代码页" },
  { label: "失败信息", note: "无法启动或中途出错时" },
  { label: "性能", note: "选择性能问题时的帧时间" },
  { label: "备注", note: "你填写的补充说明" },
];

export const SAVES_GB = 0.128;
export const CACHE_GB = 2.1;

/** Per-game settings that can override a global value. */
export type GameScale = "fit" | "int" | "stretch" | "custom";
export type GlyphSmoothing = "game" | "on" | "off";
/** "auto", "sans", "serif", or "font:<name>" for a local or imported font. */
export type FontChoice = string;

export interface GameValues {
  scale: GameScale;
  customAspect: number;
  customZoom: number;
  filter: Filter;
  smooth: GlyphSmoothing;
  ff: FastForward;
  gothic: FontChoice;
  mincho: FontChoice;
  chinese: FontChoice;
}

export type OverrideKey = keyof GameValues;

/** Global defaults with no control on the settings screen. */
export const GAME_DEFAULTS = {
  smooth: "game",
  gothic: "auto",
  mincho: "auto",
  chinese: "auto",
  customAspect: 1778,
  customZoom: 1000,
} as const;

export interface GameSetup {
  /** Code page the game's own strings are stored in. */
  nativeCodepage: number;
  exes: string[];
  exe: string;
  launchArguments?: Record<string, string>;
  discs: string[];
  fontFiles: FontFile[];
  /** The player's own font replacements, by requested family. */
  fontMap?: Record<string, string>;
  /** Player-authored mappings for each translation language. */
  vocabulary?: Record<string, Vocabulary>;
  subtitles?: SubtitleOptions;
  /** Per-game remembered audio level (0–100) and mute state. */
  volume?: number;
  muted?: boolean;
  overrides: Partial<GameValues>;
  /** Advanced settings that differ from the global ones. */
  tuning?: Tuning;
  system?: GuestSystem;
}

const exes: Record<string, string[]> = {
  g1: ["Natsukage.exe", "config.exe"],
  g2: ["Hoshikuzu.exe", "nsconfig.exe"],
  g3: ["Garasu.exe", "Setup.exe"],
  g4: ["Sennen.exe", "config.exe"],
  g5: ["Etranger.exe", "config.exe"],
  g6: ["Amaoto.exe", "Config.exe"],
  g7: ["Aonozankyo.exe", "Setup.exe"],
  g8: ["Toudaimori.exe", "nsconfig.exe"],
  g9: ["Yukidoke.exe", "config.exe"],
  g10: ["Hakuro.exe", "config.exe"],
  g11: ["Yoake.exe", "config.exe"],
  g12: ["Momiji.exe", "Setup.exe"],
};

/** Browser-preview registry files for sample library entries. */
export const fakeRegistryFiles: Record<string, string[]> = {
  g1: ["注册表恢复.bat", "注册表.reg"],
};

// Persisted separately from the library, keyed by its stable game id.
const SETUP_KEY = "adv-launcher.game-settings";
function savedSetups(): [string, GameSetup][] {
  try {
    const saved: [string, GameSetup][] = Object.entries(JSON.parse(localStorage.getItem(SETUP_KEY) ?? "{}"));
    for (const [, setup] of saved) setup.fontFiles = fontFileList(setup.fontFiles);
    return saved;
  }
  catch { return []; }
}
let setups = new Map<string, GameSetup>(savedSetups());
window.addEventListener("storage", event => {
  if (event.key === SETUP_KEY) setups = new Map(savedSetups());
});

/** The game's run setup; `codepage` is its current code page, taken as native on first load. */
export function loadGameSetup(gameId: string, codepage: number): GameSetup {
  const saved = setups.get(gameId);
  if (saved) return structuredClone(saved);
  const list = exes[gameId] ?? ["Game.exe"];
  return { nativeCodepage: codepage, exes: list, exe: list[0] ?? "Game.exe", discs: [], fontFiles: [], overrides: {} };
}

export function saveGameSetup(gameId: string, setup: GameSetup): void {
  const value = structuredClone(setup);
  const saved = Object.fromEntries(setups);
  saved[gameId] = value;
  localStorage.setItem(SETUP_KEY, JSON.stringify(saved));
  const previous = setups.get(gameId);
  setups.set(gameId, value);
  if (previous?.subtitles?.sync || value.subtitles?.sync) {
    const before = sharedSettings(previous);
    const after = sharedSettings(value);
    if (JSON.stringify(before) !== JSON.stringify(after)) publishSubtitles();
  }
}

export interface SharedSubtitles {
  code: string;
  sources: string[];
  clean: Cleanup[];
  vocabulary: Record<string, Vocabulary>;
  global: Record<string, Vocabulary>;
}

function sharedSettings(setup?: GameSetup) {
  if (!setup?.subtitles?.sync) return null;
  const { code = "", sources = [], clean = [] } = setup.subtitles;
  return { code, sources, clean, vocabulary: setup.vocabulary ?? {} };
}

// Keep the native mirror current for LAN peers and after-exit cloud pushes.
const enqueue = commandQueue();
export const subtitleSyncFailed = writable(false);
let publishing = Promise.resolve();

export function publishSubtitles() {
  const games = Object.fromEntries([...setups].filter(([, game]) => game.subtitles?.sync)
    .map(([id, game]) => [id, sharedSettings(game)]));
  const settings = { games, global: Object.keys(games).length ? globalTables() : {} };
  publishing = enqueue(() => call("set_subtitle_sync", { settings }, null))
    .then(() => subtitleSyncFailed.set(false), () => subtitleSyncFailed.set(true));
}

export function prepareSubtitleSync() {
  return publishing;
}

export function mergeSubtitleSync(gameId: string, incoming?: SharedSubtitles[]) {
  const saved = setups.get(gameId);
  if (!incoming?.length || !saved?.subtitles?.sync) return;
  const setup = structuredClone(saved);
  const options = setup.subtitles!;
  const global = globalTables();
  let globalChanged = false;
  for (const other of incoming) {
    // Preserve local choices. A different manual hook cannot share source hints.
    if (options.code === undefined && !options.sources?.length && other.code) options.code = other.code;
    if ((options.code ?? "") === other.code && !options.sources && other.sources.length) options.sources = other.sources;
    if (!options.clean && other.clean.length) options.clean = other.clean;
    for (const [id, table] of Object.entries(other.vocabulary)) {
      const local = setup.vocabulary && Object.hasOwn(setup.vocabulary, id) ? setup.vocabulary[id] : undefined;
      const value = local ? { ...local, ...mergeTables(local, table) } : table;
      setup.vocabulary = { ...setup.vocabulary, [id]: value };
    }
    for (const [key, table] of Object.entries(other.global)) {
      if (!key.startsWith("lang:")) continue;
      const local = global[key];
      const value = local ? mergeTables(local, table) : table;
      if (local && value.names === local.names && value.terms === local.terms) continue;
      global[key] = value;
      saveGlobal(key.slice(5), value);
      globalChanged = true;
    }
  }
  if (JSON.stringify(sharedSettings(saved)) !== JSON.stringify(sharedSettings(setup))) saveGameSetup(gameId, setup);
  else if (globalChanged) publishSubtitles();
}

// Font families each game's last run asked for that nothing installed
// provided, kept apart so a run's end never rewrites the game's setup.
const MISSING_FONTS_KEY = "adv-launcher.missing-fonts";
function savedMissingFonts(): Record<string, string[]> {
  try { return JSON.parse(localStorage.getItem(MISSING_FONTS_KEY) ?? "{}"); }
  catch { return {}; }
}

/** The font families `gameId`'s last run asked for that nothing installed provided. */
export function loadMissingFonts(gameId: string): string[] {
  return savedMissingFonts()[gameId] ?? [];
}

export function saveMissingFonts(gameId: string, families: string[]): void {
  const all = savedMissingFonts();
  if (families.length > 0) all[gameId] = families;
  else delete all[gameId];
  localStorage.setItem(MISSING_FONTS_KEY, JSON.stringify(all));
}

/** Returns whether `gameId` runs with `path` as a disc, a font file or its MIDI bank. */
export function setupUsesFile(gameId: string, path: string): boolean {
  const setup = setups.get(gameId);
  if (resolveSystem(prefs.system, setup?.system).soundBank === path) return true;
  return !!setup && (setup.discs.includes(path) || setup.fontFiles.some((file) => file.path === path));
}

/** Removes a deleted imported file path from the global settings and every saved game setup. */
export function removeFileFromSetups(path: string): void {
  if (prefs.system.soundBank === path) {
    delete prefs.system.soundBank;
    savePrefs();
  }
  let changed = false;
  for (const setup of setups.values()) {
    if (setup.system?.soundBank === path) {
      delete setup.system.soundBank;
      changed = true;
    }
    const discs = setup.discs.filter((item) => item !== path);
    const fonts = setup.fontFiles.filter((item) => item.path !== path);
    if (discs.length !== setup.discs.length || fonts.length !== setup.fontFiles.length) {
      setup.discs = discs;
      setup.fontFiles = fonts;
      changed = true;
    }
  }
  if (changed) {
    localStorage.setItem(SETUP_KEY, JSON.stringify(Object.fromEntries(setups)));
  }
}

/** Host action: drop cached thumbnails and shader caches. */
export function clearCache(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 400));
}

const tables = new Map<string, Map<string, number[]>>();

/** Character → bytes for a double-byte legacy encoding the platform can decode. */
function encodeTable(label: string): Map<string, number[]> {
  const cached = tables.get(label);
  if (cached) return cached;
  const table = new Map<string, number[]>();
  const decoder = new TextDecoder(label);
  for (let b = 0x80; b <= 0xff; b++) {
    const ch = decoder.decode(new Uint8Array([b]));
    if (ch.length === 1 && ch !== "�" && !table.has(ch)) table.set(ch, [b]);
  }
  // One decode per lead byte: every pair followed by a newline, split afterwards.
  for (let lead = 0x81; lead <= 0xfe; lead++) {
    const buf: number[] = [];
    for (let trail = 0x40; trail <= 0xfe; trail++) buf.push(lead, trail, 0x0a);
    decoder.decode(new Uint8Array(buf)).split("\n").forEach((ch, i) => {
      if (ch.length === 1 && ch !== "�" && !table.has(ch)) table.set(ch, [lead, 0x40 + i]);
    });
  }
  tables.set(label, table);
  return table;
}

const labels: Record<number, string> = { 932: "shift_jis", 936: "gbk", 950: "big5", 949: "euc-kr" };

/** How `text`, stored in code page `from`, reads when the game runs with code page `to`. */
export function codepagePreview(text: string, from: number, to: number): string {
  const src = labels[from];
  const dst = labels[to];
  if (from === to || !src || !dst) return text;
  try {
    const table = encodeTable(src);
    const bytes: number[] = [];
    for (const ch of text) {
      const code = ch.codePointAt(0) ?? 0;
      bytes.push(...(code < 0x80 ? [code] : (table.get(ch) ?? [0x3f])));
    }
    return new TextDecoder(dst).decode(new Uint8Array(bytes));
  } catch {
    return text;
  }
}

/** Host action: reveal the game's folder in Finder or Explorer. */
export function revealFolder(path: string): Promise<void> {
  return call("reveal_path", { path }, undefined);
}
