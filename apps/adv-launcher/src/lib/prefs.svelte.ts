/** Persisted launcher-wide preferences. */
import { DEFAULT_SKIN, resolveSkin, type SkinId, type ImmersiveBackground, type Backdrop } from "./skins";
import type { GuestSystem, Tuning } from "./report";
import type { LibrarySort } from "./arrange";
import type { Source } from "./metadata";
import { snapCollageScale } from "./collage";
import type { PlayabilityFilter } from "./types";
import { DEFAULT_BADGES, knownBadges, type CoverBadges } from "./cover-badges";

export type Theme = "system" | "light" | "dark";
export type Accent = "blue" | "sky" | "teal" | "green" | "amber" | "pink" | "violet" | "graphite";
export type Language = "auto" | "zh" | "ja" | "en";
/** How the game frame fills the window; per-game settings may also stretch. */
export type Scale = "fit" | "int";
export type Filter = "off" | "anime4k" | "cunny" | "artcnn" | "k7";
export const displayEffects = [
  { key: "dedither", label: "去抖动", options: [
    { value: "off", label: "关" },
    { value: "auto", label: "自适应" },
  ] },
  { key: "displayProfile", label: "显示风格", options: [
    { value: "Original", label: "原色" },
    { value: "Trinitron", label: "特丽珑 CRT" },
    { value: "Ccfl", label: "复古 CCFL LCD" },
    { value: "WarmPaper", label: "深夜暖纸" },
  ] },
] as const;
export type DisplayEffects = {
  [E in typeof displayEffects[number] as E["key"]]: E["options"][number]["value"];
};
export type CoverFilter = Filter | "fdat-denoise" | "fdat-detail";
export type CoverThreshold = "720p" | "1080p" | "1440p" | "all";
/** Whether the fast-forward key works while held or toggles. */
export type FastForward = "hold" | "toggle";
/** Phones and tablets: touches click where they land, or move a cursor. */
export type TouchMode = "direct" | "trackpad";

export interface SubtitleStyle {
  translationOnly: boolean;
  align?: "left" | "center";
  selectLocked?: boolean;
  /** Tap the original text to look a word up. It takes effect with a dictionary. */
  lookup: boolean;
  position: { x: number; y: number } | null;
  locked: boolean;
  scale: number;
  width: number;
  background: string;
  transparency: number;
  colorBy: "language" | "source";
  original: string;
  language: Record<string, string>;
  source: Record<string, string>;
}

export const defaultSubtitleStyle: SubtitleStyle = {
  // The game already shows the original in its own text box.
  translationOnly: true,
  lookup: true,
  position: null,
  locked: false,
  scale: 100,
  width: 90,
  background: "#111824",
  transparency: 24,
  colorBy: "language",
  original: "#ffffff",
  language: { zh: "#ffe29a", en: "#99deff" },
  source: { "1": "#9cf1cc" },
};

export interface Prefs extends DisplayEffects {
  skin: SkinId;
  backdrop: Backdrop;
  immersiveBackground: ImmersiveBackground;
  tidyCollage: boolean;
  stickerScale: number;
  theme: Theme;
  volume: number;
  muted: boolean;
  accent: Accent;
  /** Blur covers of games marked adult until revealed. */
  blurAdult: boolean;
  cardText: "left" | "center" | "hidden";
  dimOfflineCards: boolean;
  /** What each corner of a library cover shows. */
  coverBadges: CoverBadges;
  language: Language;
  scale: Scale;
  filter: Filter;
  fastForward: FastForward;
  pauseInBackground: boolean;
  showFps: boolean;
  tuning: Tuning;
  system: GuestSystem;
  subtitleStyle: SubtitleStyle;
  /** Offer Anki cards for looked-up words. */
  syncSubtitles: boolean;
  ankiCards: boolean;
  ankiDeck: string;
  /** Fetch titles and covers from VNDB. */
  fetchVndb: boolean;
  /** Ask these sources about linked works, and by name when VNDB lists nothing. */
  fetchNextmoe: boolean;
  fetchBangumi: boolean;
  /** Whose introductions come first; null follows the language. */
  sourceOrder: Source[] | null;
  /** Whether the user has answered the guide about all sources. */
  sourcesAsked: boolean;
  coverQuality: "high" | "medium" | "low";
  coverFilter: CoverFilter | "inherit";
  coverUpscaleThreshold: CoverThreshold;
  /** Whether the user has chosen automatic or manual VNDB lookup. */
  vndbAsked: boolean;
  trackPlayTime: boolean;
  autoCheckUpdates: boolean;
  lastUpdateCheck: number;
  touchMode: TouchMode;
  /** Phones and tablets: the touch controls beside the game are expanded. */
  touchControls: boolean;
  /** Phones and tablets: hide all persistent in-game controls, including the pull handle. */
  hideControls: boolean;
  /** Phones and tablets: the hidden-controls recall hint has been shown once. */
  hideControlsHintSeen: boolean;
  /** iOS: ask for JIT whenever the launcher opens, once a pairing file is imported. */
  autoJit: boolean;
  /** iOS: Files copies picked game folders into the app, for signatures that get no access to them. */
  copyImports: boolean;
  /** iOS: a folder was read in place, or the advice to copy it instead has been shown. */
  folderAccessHintSeen: boolean;
  /** iOS: the LiveContainer folder-import guidance has been shown. */
  liveContainerImportHintSeen: boolean;
  /** iOS: hide library and game-launch JIT reminders (toggled by the banner or Settings). */
  hideJitWarnings: boolean;
  /** iOS: permanently dismiss the library's missing memory extension warning. */
  hideMemoryWarning: boolean;
  /** iOS: the one-time missing memory extension dialog has been shown. */
  memoryNoticeSeen: boolean;
  librarySort: LibrarySort;
  libraryPlayability: PlayabilityFilter;
  /** Pinching the library grid changes the covers per row. */
  pinchZoom: boolean;
  /** Smallest cover width in px of the library grid, in the sidebar and phone layouts. */
  cardWide: number;
  cardPhone: number;
}

const KEY = "adv-launcher.prefs";
const defaults: Prefs = {
  skin: DEFAULT_SKIN.id,
  backdrop: "blended",
  immersiveBackground: "beam",
  tidyCollage: false,
  stickerScale: 1,
  theme: "system",
  volume: 70,
  muted: false,
  accent: "blue",
  blurAdult: true,
  cardText: "center",
  dimOfflineCards: true,
  coverBadges: DEFAULT_BADGES,
  language: "auto",
  scale: "fit",
  filter: "off",
  dedither: "off",
  displayProfile: "Original",
  fastForward: "hold",
  pauseInBackground: true,
  showFps: false,
  tuning: {},
  system: {},
  subtitleStyle: structuredClone(defaultSubtitleStyle),
  // Anki is a separate app that the player has to set up first.
  syncSubtitles: true,
  ankiCards: false,
  ankiDeck: "Hitode",
  fetchVndb: false,
  fetchNextmoe: false,
  fetchBangumi: false,
  sourceOrder: null,
  sourcesAsked: false,
  coverQuality: "high",
  coverFilter: "inherit",
  coverUpscaleThreshold: "1080p",
  vndbAsked: false,
  trackPlayTime: true,
  autoCheckUpdates: true,
  lastUpdateCheck: 0,
  touchMode: "direct",
  touchControls: true,
  hideControls: false,
  hideControlsHintSeen: false,
  autoJit: true,
  copyImports: false,
  folderAccessHintSeen: false,
  liveContainerImportHintSeen: false,
  hideJitWarnings: false,
  hideMemoryWarning: false,
  memoryNoticeSeen: false,
  librarySort: "recent",
  libraryPlayability: "all",
  pinchZoom: true,
  cardWide: 144,
  cardPhone: 96,
};

function load(): Prefs {
  try {
    const raw = localStorage.getItem(KEY);
    if (raw) {
      const { skinVersion, ...saved } = JSON.parse(raw);
      // The previous filter choices were preview-only controls.
      if (saved.filter === "smooth" || saved.filter === "sharp") saved.filter = "off";
      // Keep the former opt-out when migrating the title switch.
      if (!["left", "center", "hidden"].includes(saved.cardText)) {
        saved.cardText = saved.showCardTitles === false ? "hidden" : defaults.cardText;
      }
      delete saved.showCardTitles;
      const values = { ...defaults, ...saved, subtitleStyle: { ...defaultSubtitleStyle, ...saved.subtitleStyle } };
      values.coverBadges = knownBadges(saved.coverBadges);
      if (!["high", "medium", "low"].includes(values.coverQuality)) values.coverQuality = defaults.coverQuality;
      if (!["inherit", "off", "anime4k", "cunny", "artcnn", "k7", "fdat-denoise", "fdat-detail"].includes(values.coverFilter)) {
        values.coverFilter = defaults.coverFilter;
      }
      if (!["720p", "1080p", "1440p", "all"].includes(values.coverUpscaleThreshold)) {
        values.coverUpscaleThreshold = defaults.coverUpscaleThreshold;
      }
      if (!["all", "playable", "unplayable"].includes(values.libraryPlayability)) {
        values.libraryPlayability = defaults.libraryPlayability;
      }
      if (!Number.isFinite(values.stickerScale) || values.stickerScale < .5 || values.stickerScale > 2)
        values.stickerScale = defaults.stickerScale;
      else values.stickerScale = snapCollageScale(values.stickerScale);
      // Older profiles stored Columns even when the player never chose a style.
      // Start them on Float once, then honor any subsequent choice.
      if (skinVersion === undefined) {
        values.skin = defaults.skin;
        persist(values);
      }
      return values;
    }
  } catch {
    // Storage may be unavailable; fall back to defaults.
  }
  return { ...defaults };
}

// A local debugger grants control of the game. Do not persist the opt-in.
export const debugging = $state({ enabled: false, damage: false });
export const prefs = $state<Prefs>(load());

export function translationColor(language: string, profile: string): string {
  const style = prefs.subtitleStyle;
  return style.colorBy === "source"
    ? style.source[profile] ?? style.source["1"] ?? defaultSubtitleStyle.source["1"]!
    : style.language[language] ?? defaultSubtitleStyle.language.zh!;
}

export function subtitleBackground(): string {
  const { background, transparency } = prefs.subtitleStyle;
  return background + Math.round((100 - transparency) * 255 / 100).toString(16).padStart(2, "0");
}
export const appearance = {
  get skin() { return resolveSkin(prefs.skin); },
  get gallery() { return this.skin.layout === "immersive" || this.skin.layout === "collage"; },
  get floatingLibrary() { return this.skin.layout === "floating"; },
  get cardPanels() { return this.skin.panels === "cards"; },
  get cardMenu() { return this.skin.menu === "cards"; },
};

export function savePrefs(): void {
  persist(prefs);
}

function persist(values: Prefs): void {
  try {
    localStorage.setItem(KEY, JSON.stringify({ ...values, skinVersion: 1 }));
  } catch {
    // Not persisted this session.
  }
}
