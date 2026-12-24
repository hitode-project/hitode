import { beamThumbnail } from "./beam-palette.ts";
import type { Scheme } from "./cover-scheme.ts";
import { slantPixels } from "./scene-field.ts";
import { groundPixels, shown, SPOTS, type Ground, type Lab } from "./smooth-field.ts";

// Exact 8-bit sRGB transfer curve, shared by all cover samples.
const linear = Float64Array.from({ length: 256 }, (_, x) =>
  x <= 10 ? x / 3294.6 : ((x / 255 + 0.055) / 1.055) ** 2.4,
);

function pixelLab(pixels: Uint8ClampedArray, i: number) {
  const r = linear[pixels[i]!]!;
  const g = linear[pixels[i + 1]!]!;
  const b = linear[pixels[i + 2]!]!;
  const l = Math.cbrt(0.4122 * r + 0.5363 * g + 0.0515 * b);
  const m = Math.cbrt(0.2119 * r + 0.6807 * g + 0.1074 * b);
  const s = Math.cbrt(0.0883 * r + 0.2817 * g + 0.6300 * b);
  const x = 1.978 * l - 2.429 * m + 0.451 * s;
  const y = 0.026 * l + 0.783 * m - 0.809 * s;
  return { lightness: .210454 * l + .793618 * m - .004072 * s, x, y };
}

/** A small OKLab hue histogram, weighted toward colorful, opaque pixels. */
export function dominantHue(pixels: Uint8ClampedArray): number | undefined {
  const bins = Array<number>(36).fill(0);
  for (let i = 0; i < pixels.length; i += 4) {
    const alpha = pixels[i + 3]!;
    if (!alpha) continue;
    const { x, y } = pixelLab(pixels, i);
    const chroma = Math.hypot(x, y);
    if (chroma >= .035) bins[hueBin(x, y)]! += chroma * alpha;
  }
  const scores = pooled(bins);
  const peak = Math.max(...scores);
  return peak ? scores.indexOf(peak) * 10 : undefined;
}

const hueBin = (x: number, y: number) => (Math.round(Math.atan2(y, x) * 18 / Math.PI) + 36) % 36;
/** Pool adjacent hues, across the zero-degree boundary as well. */
const pooled = (bins: number[]) => bins.map((v, i) => 2 * v + bins[(i + 35) % 36]! + bins[(i + 1) % 36]!);
/** The angle from one hue to another, the short way round. */
const turnTo = (from: number, to: number) => ((to - from) % 360 + 540) % 360 - 180;

/** A color of the cover as it is there, and how much it counts beside the main one. */
export interface Tone { hue: number; light: number; chroma: number; share: number }

const SIDE = 24;

/** The main color of a 24 by 24 thumbnail, then up to two others well apart from it. */
export function coverTones(pixels: Uint8ClampedArray): Tone[] {
  const points: { l: number; x: number; y: number; hue: number; weight: number }[] = [];
  const bins = Array<number>(36).fill(0);
  for (let i = 0; i < SIDE * SIDE; i++) {
    const alpha = pixels[i * 4 + 3]!;
    if (alpha < 128) continue;
    const { lightness: l, x, y } = pixelLab(pixels, i * 4);
    const chroma = Math.hypot(x, y);
    if (chroma < .03) continue;
    const hue = (Math.atan2(y, x) * 180 / Math.PI + 360) % 360;
    // Hair and skin fill much of most covers and say little about them. The scene behind them reaches the edges.
    const skin = hue > 20 && hue < 85 && chroma < .11 ? .25 : 1;
    const edge = Math.max(Math.abs(i % SIDE + .5 - SIDE / 2), Math.abs(Math.floor(i / SIDE) + .5 - SIDE / 2)) / (SIDE / 2);
    const weight = Math.min(chroma, .2) * skin * (.7 + .6 * edge);
    points.push({ l, x, y, hue, weight });
    bins[hueBin(x, y)]! += weight;
  }
  const scores = pooled(bins);
  const order = scores.map((_, i) => i).sort((a, b) => scores[b]! - scores[a]!);
  const top = scores[order[0]!]!;
  const tones: Tone[] = [];
  for (const i of order) {
    if (!top || tones.length === 3 || scores[i]! <= top * .12) break;
    if (tones.some((tone) => Math.abs(turnTo(tone.hue, i * 10)) < 45)) continue;
    // The ten degrees only find the color. What it looks like is the mean of the pixels that have it.
    let l = 0, x = 0, y = 0, chroma = 0, n = 0;
    for (const p of points) {
      if (Math.abs(turnTo(p.hue, i * 10)) > 20) continue;
      l += p.l * p.weight;
      x += p.x * p.weight;
      y += p.y * p.weight;
      chroma += Math.hypot(p.x, p.y) * p.weight;
      n += p.weight;
    }
    if (!n) continue;
    tones.push({ hue: (Math.atan2(y, x) * 180 / Math.PI + 360) % 360, light: l / n, chroma: chroma / n, share: scores[i]! / top });
  }
  return tones;
}

// Preserve the backing store between reads. A failed cross-origin read
// must reset the canvas before the next (possibly local) cover.
let sampleCanvas: HTMLCanvasElement | undefined;
let ctx: CanvasRenderingContext2D | null | undefined;
function sample(image: HTMLImageElement) {
  if (!ctx) {
    const canvas = document.createElement("canvas");
    canvas.height = canvas.width = 24;
    ctx = canvas.getContext("2d", { willReadFrequently: true });
    if (!ctx) return;
    sampleCanvas = canvas;
  }
  try {
    ctx.clearRect(0, 0, 24, 24);
    ctx.drawImage(image, 0, 0, 24, 24);
    return ctx.getImageData(0, 0, 24, 24).data;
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
  const pixels = sample(image);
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

/**
 * A ground color of the night theme. Orange and yellow turn brown and olive
 * when they get dark, so their hues move on to rose and plum, as at dusk, and
 * the yellow greens to a clear green. The color stays as vivid as it was: a
 * duller one looks just as muddy.
 */
export function nightColor(lightness: number, chroma: number, hue: number): string {
  return `oklch(${lightness.toFixed(3)} ${chroma.toFixed(3)} ${Math.round(nightHue(hue))})`;
}

function nightHue(hue: number): number {
  return ((hue >= 150 ? hue : hue < 100 ? hue * -.35 : 150 - (150 - hue) * .3) + 360) % 360;
}

const clamp = (v: number, from = 0, to = 1) => Math.min(to, Math.max(from, v));

/** The colors a cover gives to the page around it. */
export function coverPalette(pixels: Uint8ClampedArray) {
  const totals = Array.from({ length: 9 }, () => ({ l: 0, a: 0, b: 0, n: 0 }));
  for (let i = 0; i < SIDE * SIDE; i++) {
    if (pixels[i * 4 + 3]! < 128) continue;
    const { lightness, x, y } = pixelLab(pixels, i * 4);
    const cell = totals[Math.floor(i / SIDE / 8) * 3 + Math.floor(i % SIDE / 8)]!;
    cell.l += lightness;
    cell.a += x;
    cell.b += y;
    cell.n++;
  }
  const [found, ...others] = coverTones(pixels);
  const hue = Math.round(found?.hue ?? 250);
  const cells = totals.map(({ l, a, b, n }) => {
    const chroma = n ? Math.hypot(a, b) / n : 0;
    return {
      light: n ? l / n : .85, chroma,
      hue: chroma < .022 ? hue : (Math.atan2(b, a) * 180 / Math.PI + 360) % 360,
    };
  });
  const side = (k: number) => (cells[k]!.light + cells[k + 3]!.light + cells[k + 6]!.light) / 3;
  const left = side(0), right = side(2);
  const gray = cells.filter(c => c.chroma > .03).length < 2;
  // A picture without colors goes by how light it is as a whole.
  const main: Tone = gray || !found
    ? { hue, light: cells.reduce((sum, c) => sum + c.light, 0) / 9, chroma: 0, share: 1 }
    : found;
  /** From dark to light, and from dull to vivid, within what covers have. */
  const height = (tone: Tone) => clamp((tone.light - .35) / .4);
  const vigor = (tone: Tone) => clamp((tone.chroma - .04) / .1);
  /** How colorful controls and words may be: a gray cover gets graphite. */
  const tint = gray ? .1 : .85 + .25 * vigor(main);
  /** The second color of the cover, for a small mark here and there. */
  const second = others[0] && !gray ? Math.round(others[0].hue) : hue;
  /**
   * The ground for the night or the day theme. The theme alone decides between
   * a dark and a light one, so the ink never flips from one cover to the next.
   * Within it a deep blue stays deeper and a pale one paler. The main color is
   * that of the buttons and lies behind the words; the others stay at the edges.
   */
  const ground = (night: boolean): Ground => {
    const lab = (l: number, c: number, h: number): Lab => {
      const turned = (h % 360 + 360) % 360;
      const wanted = gray ? .01 : c * (!night && turned > 75 && turned < 135 ? .7 : 1);
      const angle = turned * Math.PI / 180, x = Math.cos(angle), y = Math.sin(angle);
      // A screen has no dark teal as vivid as a dark blue: rather duller than another hue.
      let chroma = wanted;
      while (chroma > .01 && !shown([l, chroma * x, chroma * y])) chroma -= .004;
      return [l, chroma * x, chroma * y];
    };
    const base = night ? nightHue(main.hue) : main.hue;
    const h = height(main), v = vigor(main);
    const spots = SPOTS.map(({ strength }, i) => {
      const pick = others[i];
      const across = pick ? turnTo(base, night ? nightHue(pick.hue) : pick.hue) : 0;
      let away = clamp(across, -120, 120);
      // Yellow green looks sickly beside most colors and turns to olive at night: neither the color itself nor
      // what it makes on the way to the main one may come near it.
      const sickly = (at: number) => {
        const turned = (at % 360 + 360) % 360;
        return night ? turned > 45 && turned < 150 : turned > 85 && turned < 150;
      };
      const lost = !pick || Math.abs(across) < 25 || sickly(base + away) || sickly(base + away / 2) || (night && sickly(pick.hue));
      // Without another color the main one drifts a little, orange towards peach.
      if (lost) away = !night && base > 45 && base < 160 ? (i ? -40 : -28) : i ? -24 : 28;
      const tone = lost ? main : pick;
      return {
        color: night
          ? lab(.42 + .06 * height(tone), .13 + .04 * vigor(tone), base + away)
          : lab(.835 + .055 * height(tone), .095 + .035 * vigor(tone), base + away),
        strength: strength * (lost ? .8 : .55 + .45 * pick.share),
      };
    });
    return night
      ? { from: lab(.35 + .08 * h, .095 + .05 * v, base + 12), to: lab(.25 + .08 * h, .095 + .05 * v, base - 10), spots }
      : { from: lab(.905 + .04 * h, .04 + .035 * v, base + 12), to: lab(.785 + .08 * h, .08 + .05 * v, base - 8), spots };
  };
  /** The nine colors of the light around the cover: the same hues, clearer than the ground. */
  const glow = (night: boolean) => cells.map(c => {
    const l = night ? .42 + .32 * c.light : .72 + .18 * c.light;
    const chroma = gray ? .014 : Math.min(night ? .19 : .15, c.chroma * 2.2 + .05);
    return night && !gray ? nightColor(l, chroma, c.hue) : `oklch(${l.toFixed(3)} ${chroma.toFixed(3)} ${Math.round(c.hue)})`;
  });
  return { hue, second, tint, ground, glow, gray, fromLeft: left > right };
}

const MAX_PALETTES = 48;
type ImagePalette = ReturnType<typeof coverPalette> & { fine: Uint8ClampedArray | undefined };
const palettes = new Map<string, ImagePalette>();
export function imagePalette(image: HTMLImageElement, key = image.currentSrc || image.src) {
  const slot = cacheKey(key);
  const cached = palettes.get(slot);
  if (cached) {
    palettes.delete(slot);
    palettes.set(slot, cached);
    return cached;
  }
  const pixels = sample(image);
  if (!pixels) return;
  const palette: ImagePalette = { ...coverPalette(pixels), fine: beamThumbnail(image) };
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

const css = ([l, a, b]: Lab, alpha = 1) => `oklab(${l.toFixed(3)} ${a.toFixed(3)} ${b.toFixed(3)} / ${alpha.toFixed(2)})`;

/** The ground in plain CSS, for a page that cannot paint one. */
export function groundGradient({ from, to, spots }: Ground): string {
  return [
    ...spots.map(({ color, strength }, i) => {
      const { x, y, reach } = SPOTS[i]!;
      return `radial-gradient(${reach * 160}% ${reach * 200}% at ${x * 100}% ${y * 100}%, ${css(color, strength)}, ${css(color, 0)})`;
    }),
    `linear-gradient(150deg, ${css(from)}, ${css(to)})`,
  ].join(", ");
}

/** The ground as a small picture that the page stretches; it is kept for the next visit. */
export function groundSurface(ground: Ground): string {
  return kept(JSON.stringify(ground), (width, height) => groundPixels(ground, width, height)) ?? groundGradient(ground);
}

/** The ground under the sunbeams. `above`: the cover stands above the words, not beside them. */
export function slantSurface(scheme: Scheme, above: boolean): string {
  const { main, night } = scheme;
  return kept(JSON.stringify([scheme, above]), (width, height) => slantPixels(scheme, above, width, height))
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
