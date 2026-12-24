import { SvelteMap } from "svelte/reactivity";
import { invoke } from "@tauri-apps/api/core";
import { inTauri } from "./bridge";
import {
  isLocalCoverUrl,
  needsCoverUpscale,
  resolveCoverUpscale,
  type CoverUpscaleMode,
} from "./cover-upscale-policy";
import { prefs } from "./prefs.svelte";

const KEY = "adv-launcher.cover-upscaling";
const MODES = new Set<string>(["on", "off"]);

function loadModes(): Record<string, "on" | "off"> {
  try {
    const raw = localStorage.getItem(KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    const clean: Record<string, "on" | "off"> = {};
    for (const [id, value] of Object.entries(parsed)) {
      if (typeof value === "string" && MODES.has(value)) clean[id] = value as "on" | "off";
    }
    return clean;
  } catch {
    return {};
  }
}

const overrides = $state<Record<string, "on" | "off">>(loadModes());
const resolved = new SvelteMap<string, string>();
const naturalDims = new SvelteMap<string, readonly [number, number]>();
const inFlight = new Set<string>();

function persist(): void {
  try {
    if (Object.keys(overrides).length) localStorage.setItem(KEY, JSON.stringify(overrides));
    else localStorage.removeItem(KEY);
  } catch {
    // Storage may be unavailable.
  }
}

export function coverUpscaleMode(gameId: string): CoverUpscaleMode {
  return overrides[gameId] ?? "auto";
}

export function setCoverUpscaleMode(gameId: string, mode: CoverUpscaleMode): void {
  if (mode === "auto") delete overrides[gameId];
  else overrides[gameId] = mode;
  persist();
}

export function rememberCoverDimensions(coverUrl: string, width: number, height: number): void {
  if (!isLocalCoverUrl(coverUrl) || !(width > 0) || !(height > 0)) return;
  const known = naturalDims.get(coverUrl);
  if (known && known[0] === width && known[1] === height) return;
  if (naturalDims.size >= 512) {
    const oldest = naturalDims.keys().next().value;
    if (oldest !== undefined) naturalDims.delete(oldest);
  }
  naturalDims.set(coverUrl, [width, height]);
}

export function knownCoverDimensions(coverUrl: string | undefined): readonly [number, number] | undefined {
  return coverUrl ? naturalDims.get(coverUrl) : undefined;
}

/**
 * The URL to display for a large cover: returns the cached 2x upscaled URL when
 * active policy and dimensions qualify, otherwise the original `coverUrl`.
 */
export function resolvedCoverUrl(gameId: string, coverUrl: string | undefined): string | undefined {
  if (!isLocalCoverUrl(coverUrl)) return coverUrl;
  const plan = resolveCoverUpscale(
    coverUpscaleMode(gameId),
    prefs.coverFilter,
    prefs.filter,
    prefs.coverUpscaleThreshold,
  );
  if (!plan) return coverUrl;
  const dims = naturalDims.get(coverUrl);
  if (dims && !needsCoverUpscale(dims[0], dims[1], plan.threshold)) return coverUrl;
  return resolved.get(`${plan.filter}:${coverUrl}`) ?? coverUrl;
}

function preload(url: string): Promise<boolean> {
  return new Promise((done) => {
    const img = new Image();
    img.onload = () => done(true);
    img.onerror = () => done(false);
    img.src = url;
  });
}

/**
 * Triggers on-demand background upscaling for a local cover when the active
 * policy (global/cover filter, auto threshold, and per-game override) qualifies.
 */
export function requestCoverUpscale(
  gameId: string,
  coverUrl: string | undefined,
  naturalWidth: number,
  naturalHeight: number,
): void {
  if (!isLocalCoverUrl(coverUrl)) return;
  rememberCoverDimensions(coverUrl, naturalWidth, naturalHeight);
  if (!inTauri) return;
  const plan = resolveCoverUpscale(
    coverUpscaleMode(gameId),
    prefs.coverFilter,
    prefs.filter,
    prefs.coverUpscaleThreshold,
  );
  if (!plan || !needsCoverUpscale(naturalWidth, naturalHeight, plan.threshold)) return;
  const cacheKey = `${plan.filter}:${coverUrl}`;
  if (resolved.has(cacheKey) || inFlight.has(cacheKey)) return;
  inFlight.add(cacheKey);
  void invoke<string | null>("cover_upscale", {
    cover: coverUrl,
    filter: plan.filter,
    threshold: plan.threshold,
  })
    .then(async (upscaledUrl) => {
      if (!upscaledUrl) return;
      if (await preload(upscaledUrl)) resolved.set(cacheKey, upscaledUrl);
    })
    .catch(() => {
      // Keep showing the original cover when GPU upscaling is unavailable.
    })
    .finally(() => {
      inFlight.delete(cacheKey);
    });
}
