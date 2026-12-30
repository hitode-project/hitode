import type { GameValues } from "./fake-settings";
import type { SubtitleStyle } from "./prefs.svelte";
import type { PortablePreferences, PortableSettings } from "./save-sync.svelte";

const globals = [
  "skin", "backdrop", "immersiveBackground", "tidyCollage", "stickerScale", "theme", "accent",
  "blurAdult", "cardText", "dimOfflineCards", "language", "librarySort", "coverQuality", "coverFilter",
  "coverUpscaleThreshold", "ankiDeck", "scale", "filter", "dedither", "displayProfile", "fastForward",
  "pauseInBackground", "showFps",
] as const satisfies readonly (keyof PortablePreferences)[];

const overrides = [
  "scale", "customAspect", "customZoom", "filter", "smooth", "ff", "gothic", "mincho", "chinese",
  "dedither", "displayProfile",
] as const satisfies readonly (keyof GameValues)[];

function safe(text: string) {
  return !/[/\\\x00-\x1f\x7f]|\.\.|^~/.test(text) && new TextEncoder().encode(text).length <= 256;
}

function fields<T extends object>(values: Partial<T>, keys: readonly (keyof T)[]) {
  const result: Partial<T> = {};
  for (const key of keys) {
    const value = values[key];
    if (typeof value === "boolean" || (typeof value === "number" && Number.isFinite(value)) ||
        (typeof value === "string" && safe(value))) result[key] = value as T[keyof T];
  }
  return result;
}

function style(value: SubtitleStyle) {
  const flat = fields(value, ["translationOnly", "align", "selectLocked", "lookup", "locked", "scale",
    "width", "background", "transparency", "colorBy", "original"]);
  const colors = (map: Record<string, string>) => Object.fromEntries(Object.entries(map ?? {})
    .filter(([k, v]) => safe(k) && typeof v === "string" && v.startsWith("#") && safe(v)));
  const pos = value.position;
  return {
    ...flat, language: colors(value.language), source: colors(value.source),
    position: pos && Number.isFinite(pos.x) && Number.isFinite(pos.y) ? { x: pos.x, y: pos.y } : null,
  };
}

export function portableGlobals(values: Partial<PortablePreferences>): Partial<PortablePreferences> {
  const result = fields<PortablePreferences>(values, globals);
  if (values.subtitleStyle) result.subtitleStyle = style(values.subtitleStyle) as SubtitleStyle;
  return result;
}

export function portableOverrides(values: Partial<GameValues>) {
  return fields<GameValues>(values, overrides);
}

/** The host has resolved timestamps. Preserve edits made while waiting for its reply. */
export function mergedGlobals(merged: PortableSettings, before: Partial<PortablePreferences>, now: Partial<PortablePreferences>) {
  const changes = Object.fromEntries(Object.entries(merged.global).flatMap(([key, field]) => {
    const k = key as keyof PortablePreferences;
    return JSON.stringify(before[k]) === JSON.stringify(now[k]) ? [[key, field.value]] : [];
  }));
  return portableGlobals(changes);
}
