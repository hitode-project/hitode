/** Persisted launcher-wide preferences. */
import type { MetadataSource } from "./metadata.svelte";
import type { LibrarySort } from "./arrange";

export type Theme = "system" | "light" | "dark";
export type Accent = "blue" | "green" | "graphite";
export type Language = "auto" | "zh" | "ja" | "en";
/** How the game frame fills the window; per-game settings may also stretch. */
export type Scale = "fit" | "int";
export type Filter = "off" | "anime4k" | "cunny" | "artcnn" | "k7";
/** Whether the fast-forward key works while held or toggles. */
export type FastForward = "hold" | "toggle";
/** Phones and tablets: touches click where they land, or move a cursor. */
export type TouchMode = "direct" | "trackpad";

export interface SubtitleStyle {
  translationOnly?: boolean;
  position: { x: number; y: number } | null;
  locked: boolean;
  scale: number;
  width: number;
  lines: number;
  background: string;
  transparency: number;
  colorBy: "language" | "source";
  original: string;
  language: Record<string, string>;
  source: Record<string, string>;
}

export const defaultSubtitleStyle: SubtitleStyle = {
  position: null,
  locked: false,
  scale: 100,
  width: 90,
  lines: 3,
  background: "#111824",
  transparency: 24,
  colorBy: "language",
  original: "#ffffff",
  language: { zh: "#ffe29a", en: "#99deff" },
  source: { "1": "#9cf1cc", "2": "#ffc3ed" },
};

export interface Prefs {
  theme: Theme;
  volume: number;
  muted: boolean;
  accent: Accent;
  /** Blur covers of games marked adult until revealed. */
  blurAdult: boolean;
  language: Language;
  scale: Scale;
  filter: Filter;
  fastForward: FastForward;
  pauseInBackground: boolean;
  showFps: boolean;
  subtitleStyle: SubtitleStyle;
  metadataSource: MetadataSource;
  /** Automatic lookup applies only to the chosen source. */
  fetchVndb: boolean;
  /** Whether the user has chosen automatic or manual lookup. */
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
  /** iOS: the LiveContainer folder-import guidance has been shown. */
  liveContainerImportHintSeen: boolean;
  /** iOS: permanently dismiss library and game-launch JIT warnings. */
  hideJitWarnings: boolean;
  /** iOS: permanently dismiss the library's missing memory extension warning. */
  hideMemoryWarning: boolean;
  /** iOS: the one-time missing memory extension dialog has been shown. */
  memoryNoticeSeen: boolean;
  librarySort: LibrarySort;
  /** Pinching the library grid changes the covers per row. */
  pinchZoom: boolean;
  /** Smallest cover width in px of the library grid, in the sidebar and phone layouts. */
  cardWide: number;
  cardPhone: number;
}

const KEY = "adv-launcher.prefs";
const defaults: Prefs = {
  theme: "system",
  volume: 70,
  muted: false,
  accent: "blue",
  blurAdult: true,
  language: "auto",
  scale: "fit",
  filter: "off",
  fastForward: "hold",
  pauseInBackground: true,
  showFps: false,
  subtitleStyle: defaultSubtitleStyle,
  metadataSource: "vndb",
  fetchVndb: false,
  vndbAsked: false,
  trackPlayTime: true,
  autoCheckUpdates: true,
  lastUpdateCheck: 0,
  touchMode: "direct",
  touchControls: true,
  hideControls: false,
  hideControlsHintSeen: false,
  autoJit: true,
  liveContainerImportHintSeen: false,
  hideJitWarnings: false,
  hideMemoryWarning: false,
  memoryNoticeSeen: false,
  librarySort: "recent",
  pinchZoom: true,
  cardWide: 132,
  cardPhone: 96,
};

function load(): Prefs {
  try {
    const raw = localStorage.getItem(KEY);
    if (raw) {
      const saved = JSON.parse(raw);
      // The previous filter choices were preview-only controls.
      if (saved.filter === "smooth" || saved.filter === "sharp") saved.filter = "off";
      return { ...defaults, ...saved };
    }
  } catch {
    // Storage may be unavailable; fall back to defaults.
  }
  return { ...defaults };
}

export const prefs = $state<Prefs>(load());

export function subtitleBackground(): string {
  const { background, transparency } = prefs.subtitleStyle;
  return background + Math.round((100 - transparency) * 255 / 100).toString(16).padStart(2, "0");
}

export function savePrefs(): void {
  try {
    localStorage.setItem(KEY, JSON.stringify(prefs));
  } catch {
    // Not persisted this session.
  }
}
