import type { CoverFilter, Filter } from "./prefs.svelte";

export type CoverUpscaleMode = "auto" | "on" | "off";
export type CoverThreshold = "720p" | "1080p" | "1440p" | "all";
export type ActiveFilter = Exclude<CoverFilter, "off">;

/** Fallback filter when a user manually forces upscaling on a cover while all filters are off. */
export const MANUAL_FALLBACK_FILTER: ActiveFilter = "cunny";

const MIN_EDGE = 16;
const MAX_INPUT_EDGE = 2560;
const LOCAL_PREFIXES = ["cover://localhost/", "http://cover.localhost/", "https://cover.localhost/"];

export function effectiveCoverFilter(coverFilter: CoverFilter | "inherit", globalFilter: Filter): CoverFilter {
  return coverFilter === "inherit" ? globalFilter : coverFilter;
}

export function resolveCoverUpscale(
  mode: CoverUpscaleMode,
  coverFilter: CoverFilter | "inherit",
  globalFilter: Filter,
  threshold: CoverThreshold,
): { filter: ActiveFilter; threshold: CoverThreshold } | null {
  if (mode === "off") return null;
  const eff = effectiveCoverFilter(coverFilter, globalFilter);
  if (mode === "on") {
    return { filter: eff === "off" ? MANUAL_FALLBACK_FILTER : eff, threshold: "all" };
  }
  if (eff === "off") return null;
  return { filter: eff, threshold };
}

export function needsCoverUpscale(width: number, height: number, threshold: CoverThreshold): boolean {
  if (!Number.isFinite(width) || !Number.isFinite(height)) return false;
  const short = Math.min(width, height);
  const long = Math.max(width, height);
  if (short < MIN_EDGE || long > MAX_INPUT_EDGE) return false;
  switch (threshold) {
    case "720p":
      return short < 720 && long < 1280;
    case "1080p":
      return short < 1080 && long < 1920;
    case "1440p":
      return short < 1440 && long < 2560;
    case "all":
      return true;
  }
}

export function isLocalCoverUrl(url: string | undefined): url is string {
  if (!url) return false;
  for (const prefix of LOCAL_PREFIXES) {
    if (url.startsWith(prefix)) {
      const rest = url.slice(prefix.length);
      return rest.length > 0 && !rest.includes("/");
    }
  }
  return false;
}
