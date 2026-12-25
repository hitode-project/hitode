import { beamPalette, type BeamPalette } from "./beam-palette.ts";
import { isSkinTone, redHair, type Scheme } from "./cover-scheme.ts";
import { clamp, pixelLab, reachable, sideOf, type Lab } from "./oklab.ts";
import { ambientPixels, slantPixels } from "./scene-field.ts";

/** A small OKLab hue histogram, weighted toward colorful non-skin pixels. */
export function dominantHue(pixels: Uint8ClampedArray): number | undefined {
  const bins = Array<number>(36).fill(0);
  const count = pixels.length >>> 2;
  const side = count >= 64 ? sideOf(pixels) : 0;
  for (let p = 0; p < count; p++) {
    const i = p * 4;
    const alpha = pixels[i + 3]!;
    if (!alpha) continue;
    const { lightness: l, x, y } = pixelLab(pixels, i);
    const chroma = Math.hypot(x, y);
    if (chroma < .035 || l < .14) continue;
    const hue = (Math.atan2(y, x) * 180 / Math.PI + 360) % 360;
    const tone = isSkinTone(hue, chroma) ? .14 : redHair(l, chroma, hue, .18);
    const dark = chroma < .08 ? clamp((l - .14) / .14) : 1;
    const rim = side
      ? .65 + .55 * (Math.max(Math.abs(p % side + .5 - side / 2), Math.abs(Math.floor(p / side) + .5 - side / 2)) / (side / 2))
      : 1;
    bins[hueBin(x, y)]! += Math.min(chroma, .16) * alpha * tone * dark * rim;
  }
  const scores = pooled(bins);
  const peak = Math.max(...scores);
  return peak ? scores.indexOf(peak) * 10 : undefined;
}

const hueBin = (x: number, y: number) => (Math.round(Math.atan2(y, x) * 18 / Math.PI) + 36) % 36;
/** Pool adjacent hues, across the zero-degree boundary as well. */
const pooled = (bins: number[]) => bins.map((v, i) => 2 * v + bins[(i + 35) % 36]! + bins[(i + 1) % 36]!);

const GRID_SIDE = 24;
const PALETTE_SIDE = 48;

// Preserve the backing store between reads. A failed cross-origin read
// must reset the canvas before the next (possibly local) cover.
let sampleCanvas: HTMLCanvasElement | undefined;
let ctx: CanvasRenderingContext2D | null | undefined;
function sample(image: HTMLImageElement, side: number) {
  if (!ctx || !sampleCanvas) {
    const canvas = document.createElement("canvas");
    ctx = canvas.getContext("2d", { willReadFrequently: true });
    if (!ctx) return;
    sampleCanvas = canvas;
  }
  if (sampleCanvas.width !== side || sampleCanvas.height !== side) {
    sampleCanvas.width = sampleCanvas.height = side;
  }
  try {
    // High-quality downsampling prevents scattered point aliasing on large covers.
    if (side > GRID_SIDE) ctx.imageSmoothingQuality = "high";
    ctx.clearRect(0, 0, side, side);
    ctx.drawImage(image, 0, 0, side, side);
    return ctx.getImageData(0, 0, side, side).data;
  } catch {
    if (sampleCanvas) sampleCanvas.width = sampleCanvas.height = 0;
    sampleCanvas = undefined;
    ctx = undefined;
    // Some webviews can display a custom-protocol image but deny pixel access.
    return undefined;
  }
}

/** Short fingerprint for inline `data:` URIs so global caches never pin multi-MB strings. */
function cacheKey(raw: string): string {
  if (!raw.startsWith("data:") || raw.length <= 256) return raw;
  let hash = 2166136261;
  const step = Math.max(1, Math.floor(raw.length / 64));
  for (let i = 0; i < raw.length; i += step) {
    hash = Math.imul(hash ^ raw.charCodeAt(i), 16777619);
  }
  return `inline:${raw.length}:${(hash >>> 0).toString(36)}:${raw.slice(-16)}`;
}

// The floating grid already sampled the cover before the detail opens.
const MAX_HUES = 128;
const hues = new Map<string, number | undefined>();
const inlineHues = new WeakMap<object, { key: string; hue: number | undefined }>();
export function peekCoverHue(image: HTMLImageElement, owner?: object): { hit: boolean; hue: number | undefined } {
  const key = image.currentSrc || image.src;
  if (owner && key.startsWith("data:")) {
    const known = inlineHues.get(owner);
    if (known?.key === key) return { hit: true, hue: known.hue };
    return { hit: false, hue: undefined };
  }
  if (hues.has(key)) {
    const val = hues.get(key);
    hues.delete(key);
    hues.set(key, val);
    return { hit: true, hue: val };
  }
  return { hit: false, hue: undefined };
}

export function coverHue(image: HTMLImageElement, owner?: object): number | undefined {
  const cached = peekCoverHue(image, owner);
  if (cached.hit) return cached.hue;
  const key = image.currentSrc || image.src;
  const pixels = sample(image, GRID_SIDE);
  const hue = pixels && dominantHue(pixels);
  // Never retain an inline cover beyond the lifetime of its game.
  if (key.startsWith("data:")) {
    if (owner) inlineHues.set(owner, { key, hue });
  } else if (key) {
    if (hues.size >= MAX_HUES) hues.delete(hues.keys().next().value!);
    hues.set(key, hue);
  }
  return hue;
}

export type CoverPalette = BeamPalette;

/** The colors a cover gives to the page around it. */
export function coverPalette(pixels: Uint8ClampedArray): CoverPalette {
  return beamPalette(pixels);
}

const MAX_PALETTES = 48;
const palettes = new Map<string, CoverPalette>();
export function imagePalette(image: HTMLImageElement, key = image.currentSrc || image.src): CoverPalette | undefined {
  const slot = cacheKey(key);
  const cached = palettes.get(slot);
  if (cached) {
    palettes.delete(slot);
    palettes.set(slot, cached);
    return cached;
  }
  const pixels = sample(image, PALETTE_SIDE);
  if (!pixels) return;
  const palette = coverPalette(pixels);
  if (palettes.size >= MAX_PALETTES) palettes.delete(palettes.keys().next().value!);
  palettes.set(slot, palette);
  return palette;
}

const SURFACE = { width: 80, height: 50 };
const MAX_SURFACES = 20;
const surfaces = new Map<string, string>();
let surfaceCanvas: HTMLCanvasElement | undefined;
let surfaceCtx: CanvasRenderingContext2D | null | undefined;

/** Releases cached offscreen canvases and rasterized surfaces while a game runs or the app hides. */
export function releaseCoverHueMemory(): void {
  surfaces.clear();
  if (surfaceCanvas) surfaceCanvas.width = surfaceCanvas.height = 0;
  surfaceCanvas = undefined;
  surfaceCtx = undefined;
  if (sampleCanvas) sampleCanvas.width = sampleCanvas.height = 0;
  sampleCanvas = undefined;
  ctx = undefined;
}

const labCss = ([l, a, b]: Lab) => `oklab(${l.toFixed(3)} ${a.toFixed(3)} ${b.toFixed(3)})`;

/** A calm single-hue tonal wash derived from the cover's clean scheme. */
export function solidSurface({ main, night, gray, deep }: Scheme, above = false): string {
  // By day a dark cover stays on quiet parchment/stone tinted by its highlight rather than pastel pink.
  if (!night && deep) {
    const from = reachable(.955, gray ? .008 : Math.min(.022, deep.peak.c * .16), deep.peak.h);
    const to = reachable(.885, gray ? .008 : Math.min(.048, deep.peak.c * .34), deep.peak.h);
    return `linear-gradient(${above ? "to top" : "135deg"}, ${labCss(from)}, ${labCss(to)})`;
  }
  const from = night
    ? reachable(clamp(main.l - .14, .19, .27), gray ? .008 : main.c * .52, main.h)
    : reachable(clamp(main.l + .14, .89, .95), gray ? .008 : main.c * .34, main.h);
  const to = night
    ? reachable(clamp(main.l - .04, .24, .36), gray ? .008 : main.c * .78, main.h)
    : reachable(clamp(main.l + .04, .79, .89), gray ? .008 : main.c * .68, main.h);
  return `linear-gradient(${above ? "to top" : "135deg"}, ${labCss(from)}, ${labCss(to)})`;
}

/** The soft ambient ground for Glow, Type and LaunchBackdrop, kept as a small stretched PNG. */
export function ambientSurface(scheme: Scheme, above = false, calm = false): string {
  return kept(JSON.stringify(["ambient", scheme, above, calm]), (width, height) => ambientPixels(scheme, above, calm, width, height))
    ?? solidSurface(scheme, above);
}

/** The ground under the sunbeams. `above`: the cover stands above the words, not beside them. */
export function slantSurface(scheme: Scheme, above: boolean): string {
  const { main, night } = scheme;
  return kept(JSON.stringify(["slant", scheme, above]), (width, height) => slantPixels(scheme, above, width, height))
    ?? `linear-gradient(to ${above ? "top" : "right"}, oklch(${night ? .2 : .965} .018 ${main.h.toFixed(1)}) 25%, oklch(${main.l.toFixed(3)} ${main.c.toFixed(3)} ${main.h.toFixed(1)}))`;
}

type Painter = (width: number, height: number) => Uint8ClampedArray;
function kept(key: string, paint: Painter): string | null {
  let surface = surfaces.get(key);
  if (surface) surfaces.delete(key);
  else {
    const painted = paintSurface(paint);
    if (!painted) return null;
    surface = painted;
    if (surfaces.size >= MAX_SURFACES) surfaces.delete(surfaces.keys().next().value!);
  }
  surfaces.set(key, surface);
  return surface;
}

function paintSurface(paint: Painter): string | null {
  if (typeof document === "undefined") return null;
  try {
    const { width, height } = SURFACE;
    if (!surfaceCanvas || !surfaceCtx) {
      const canvas = document.createElement("canvas");
      canvas.width = width;
      canvas.height = height;
      surfaceCtx = canvas.getContext("2d");
      if (!surfaceCtx) return null;
      surfaceCanvas = canvas;
    }
    const image = surfaceCtx.createImageData(width, height);
    image.data.set(paint(width, height));
    surfaceCtx.putImageData(image, 0, 0);
    const url = surfaceCanvas.toDataURL("image/png");
    return url.startsWith("data:image/png;base64,") ? `url("${url}") 0 0 / 100% 100% no-repeat` : null;
  } catch {
    surfaceCanvas = undefined;
    surfaceCtx = undefined;
    return null;
  }
}
