import { call, inTauri } from "./bridge";
import { imagePalette } from "./cover-hue";

/**
 * The colors of a loaded cover, or undefined if it cannot be read. `current`
 * tells whether the caller still wants them.
 */
export async function readPalette(image: HTMLImageElement, id: string, current: () => boolean) {
  const palette = imagePalette(image);
  if (palette || !inTauri) return palette;
  // Custom-protocol covers display normally but may taint the canvas. Read a
  // copy through the native API instead, and keep it under the cover's URL.
  const copy = new Image();
  const key = image.currentSrc || image.src;
  try {
    copy.src = await call<string>("cover_current", { id, url: key || null }, "");
    if (!current()) return;
    await copy.decode();
    return current() ? imagePalette(copy, key) : undefined;
  } catch {
    // Missing or unreadable art uses the theme fallback.
    return undefined;
  } finally {
    copy.src = "";
  }
}
