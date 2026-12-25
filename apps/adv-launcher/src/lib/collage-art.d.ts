import type { Accent } from "./prefs.svelte";
import type { Sticker } from "./collage";

/** CSS images and decorative silhouettes drawn in the coordinates of the board. */
export function illustrations(phone: boolean): {
  preview(accent: Accent, dark: boolean): string;
  motif(accent: Accent, dark: boolean): string;
  sky(accent: Accent, dark: boolean): readonly [string, string];
  frameColor(accent: Accent, dark: boolean): string;
  ground(accent: Accent, dark: boolean, raw?: boolean): { svg: string; ratio: number } | undefined;
  background(accent: Accent, dark: boolean, height: number, raw?: boolean): string;
  cats(items: { id: string }[], positions: Record<string, Sticker>, border: number, dark: boolean): { s: string }[];
  cap(id: string, width: number, over: number): string;
  flakes(id: string, count: number, min: number, max: number, alpha: number): string;
  clear(): void;
};
