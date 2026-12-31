import type { RunSummary, Novel, Work } from "./host";

/** Why a library entry cannot be launched right now. */
export type Offline = "disk" | "missing" | "unlinked";

export interface Game {
  id: string;
  vndb?: Novel | null;
  /** The linked work at sources other than VNDB; see metadata.ts. */
  works?: Work[];
  coverUrl?: string | undefined;
  customCover?: string | null;
  immersiveCover?: string | null;
  /** Preferred large artwork for Immersive mode (custom immersive art, source banner, or cover). */
  immersiveUrl?: string | undefined;
  title: string;
  brand: string;
  year: number;
  /** Placeholder cover class from covers.css until real cover art is wired. */
  cover: string;
  /** Guest ANSI code page; 932 is Japanese. */
  codepage: number;
  /** Folder of the game as mounted; shown when it is offline. */
  path: string;
  /** Main program, relative to `path`. */
  exe: string;
  /** Unix milliseconds of the last session end; null if never started. */
  lastPlayed: number | null;
  playMinutes: number;
  favorite: boolean;
  nsfw: boolean;
  offline: Offline | null;
  /** The files are on a removable volume, a network share or a server. */
  external: boolean;
  /** Minutes played on each of the last 30 days, oldest first. */
  daily: number[];
  /** Seconds played per local day ("YYYY-MM-DD"), all of it; empty in the browser preview. */
  history: Record<string, number>;
  /** Run summary of the last run, kept across restarts; null if none was recorded. */
  lastSummary: RunSummary | null;
  sessions30: number;
  /** Until its setup has run: the setup program on its disc. */
  setup?: string | null;
  /** True for archived play records whose game has been removed from the active library. */
  archived?: boolean | undefined;
  /** Unix milliseconds when the game was removed from the library. */
  archivedAt?: number | undefined;
}

export type LibraryFilter = "all" | "recent" | "favorite" | "unstarted";
export type PlayabilityFilter = "all" | "playable" | "unplayable";
