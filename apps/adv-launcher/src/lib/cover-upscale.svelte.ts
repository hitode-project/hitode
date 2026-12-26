import { SvelteMap, SvelteSet } from "svelte/reactivity";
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
const failed = new SvelteSet<string>();
const inFlight = new Map<string, Promise<void>>();
let maintaining = false;

export function coverPlan(mode: CoverUpscaleMode) {
  return resolveCoverUpscale(mode, prefs.coverFilter, prefs.filter, prefs.coverUpscaleThreshold);
}

export function storagePolicy() {
  return {
    default: coverPlan("auto"),
    overrides: Object.fromEntries(Object.entries(overrides).map(([id, mode]) => [id, coverPlan(mode)])),
  };
}

// Finish pending writes and preloads before changing disk and webview caches together.
export async function maintainCovers<T>(work: () => Promise<T>): Promise<T> {
  if (maintaining) throw Error("Cover maintenance in progress");
  maintaining = true;
  try {
    await Promise.all(inFlight.values());
    return await work();
  } finally {
    maintaining = false;
  }
}

function variant(key: string) {
  const filter = key.slice(0, key.indexOf(":"));
  return filter + "/" + key.slice(key.lastIndexOf("/") + 1, key.lastIndexOf("."));
}

// Saving a different cover can prune the old file and all of its variants.
// Re-selecting that image later must consult the host again.
export function forgetReplacedCover(url: string) {
  const suffix = ":" + url;
  for (const key of resolved.keys()) if (key.endsWith(suffix)) resolved.delete(key);
  for (const key of failed) if (key.endsWith(suffix)) failed.delete(key);
  for (const key of inFlight.keys()) if (key.endsWith(suffix)) inFlight.delete(key);
}

export function forgetUpscales(removed?: string[]) {
  if (!removed) {
    // A failed directory walk may have removed part of the requested set.
    resolved.clear();
    failed.clear();
    return;
  }
  const keys = new Set(removed);
  for (const key of resolved.keys()) if (keys.has(variant(key))) resolved.delete(key);
  for (const key of failed) if (keys.has(variant(key))) failed.delete(key);
}

export async function rebuildCover(gameId: string, cover: string): Promise<boolean> {
  const plan = coverPlan(coverUpscaleMode(gameId));
  if (!plan || !isLocalCoverUrl(cover)) return false;
  return maintainCovers(async () => {
    const url = await invoke<string | null>("cover_upscale", { cover, ...plan, refresh: true });
    if (!url || !(await preload(url))) return false;
    const key = `${plan.filter}:${plan.threshold}:${cover}`;
    forgetUpscales([variant(key)]);
    resolved.set(key, url);
    return true;
  });
}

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
 * Effective natural width to size a cover slot for: anticipates at least a 2x
 * boost while an eligible background upscale is pending so framed portrait
 * cards do not shrink on initial low-res load and jump back a second later.
 */
export function expectedCoverNaturalWidth(
  gameId: string,
  coverUrl: string | undefined,
  naturalWidth: number,
  naturalHeight: number,
): number {
  if (!inTauri || !isLocalCoverUrl(coverUrl) || !(naturalWidth > 0) || !(naturalHeight > 0)) {
    return naturalWidth;
  }
  const plan = coverPlan(coverUpscaleMode(gameId));
  if (!plan || !needsCoverUpscale(naturalWidth, naturalHeight, plan.threshold)) return naturalWidth;
  const cacheKey = `${plan.filter}:${plan.threshold}:${coverUrl}`;
  if (failed.has(cacheKey)) return naturalWidth;
  return naturalWidth * 2;
}

/**
 * The URL to display for a large cover: returns the cached upscaled URL when
 * active policy and dimensions qualify, otherwise the original `coverUrl`.
 */
export function resolvedCoverUrl(gameId: string, coverUrl: string | undefined): string | undefined {
  if (!isLocalCoverUrl(coverUrl)) return coverUrl;
  const plan = coverPlan(coverUpscaleMode(gameId));
  if (!plan) return coverUrl;
  const dims = naturalDims.get(coverUrl);
  if (dims && !needsCoverUpscale(dims[0], dims[1], plan.threshold)) return coverUrl;
  return resolved.get(`${plan.filter}:${plan.threshold}:${coverUrl}`) ?? coverUrl;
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
  const plan = coverPlan(coverUpscaleMode(gameId));
  if (!plan || !needsCoverUpscale(naturalWidth, naturalHeight, plan.threshold)) return;
  const cacheKey = `${plan.filter}:${plan.threshold}:${coverUrl}`;
  if (maintaining || resolved.has(cacheKey) || inFlight.has(cacheKey)) return;
  const pending = invoke<string | null>("cover_upscale", {
    cover: coverUrl,
    filter: plan.filter,
    threshold: plan.threshold,
  })
    .then(async (upscaledUrl) => {
      const ready = upscaledUrl && (await preload(upscaledUrl));
      if (inFlight.get(cacheKey) !== pending) return;
      if (!ready || !upscaledUrl) {
        failed.add(cacheKey);
        return;
      }
      failed.delete(cacheKey);
      resolved.set(cacheKey, upscaledUrl);
    })
    .catch(() => {
      // Keep showing the original cover when GPU upscaling is unavailable.
      if (inFlight.get(cacheKey) === pending) failed.add(cacheKey);
    })
    .finally(() => {
      if (inFlight.get(cacheKey) === pending) inFlight.delete(cacheKey);
    });
  inFlight.set(cacheKey, pending);
}
