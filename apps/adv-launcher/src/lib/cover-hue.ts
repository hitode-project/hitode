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
  return histogram(pixels);
}

interface Cell { l: number; a: number; b: number; n: number }

/** Share the color conversion with the nine immersive cells. Both sums
 * retain the original row order, including how they handle partial alpha. */
function histogram(pixels: Uint8ClampedArray, cells?: Cell[]) {
  const bins = Array<number>(36).fill(0);
  for (let i = 0; i < pixels.length; i += 4) {
    const alpha = pixels[i + 3]!;
    if (!alpha) continue;
    const { lightness, x, y } = pixelLab(pixels, i);
    if (cells && alpha >= 128) {
      const cell = cells[Math.floor(i / (4 * 24 * 8)) * 3 + Math.floor(i / 32) % 3]!;
      cell.l += lightness;
      cell.a += x;
      cell.b += y;
      cell.n++;
    }
    const chroma = Math.hypot(x, y);
    if (chroma < 0.035) continue;
    const bin = (Math.round(Math.atan2(y, x) * 18 / Math.PI) + 36) % 36;
    bins[bin]! += chroma * alpha;
  }
  // Pool adjacent hues across the zero-degree boundary as well.
  const scores = bins.map((v, i) => 2 * v + bins[(i + 35) % 36]! + bins[(i + 1) % 36]!);
  const peak = Math.max(...scores);
  return peak ? scores.indexOf(peak) * 10 : undefined;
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
  const turned = hue >= 150 ? hue : hue < 100 ? hue * -.35 : 150 - (150 - hue) * .3;
  return `oklch(${lightness.toFixed(3)} ${chroma.toFixed(3)} ${Math.round((turned + 360) % 360)})`;
}

/** Average opaque pixels in each ninth of a 24 by 24 thumbnail in OKLab. */
export function coverPalette(pixels: Uint8ClampedArray) {
  const totals = Array.from({ length: 9 }, () => ({ l: 0, a: 0, b: 0, n: 0 }));
  const hue = histogram(pixels, totals) ?? 250;
  const cells = totals.map(({ l, a, b, n }) => {
    const chroma = n ? Math.hypot(a, b) / n : 0;
    return {
      light: n ? l / n : .85, chroma,
      hue: chroma < .022 ? hue : (Math.atan2(b, a) * 180 / Math.PI + 360) % 360,
    };
  });
  const side = (k: number) => (cells[k]!.light + cells[k + 3]!.light + cells[k + 6]!.light) / 3;
  const left = side(0), right = side(2);
  // 0 for a bright cover, 1 for a somber one.
  const deep = Math.min(1, Math.max(0, (.68 - (left + right) / 2) / .3));
  const gray = cells.filter(c => c.chroma > .03).length < 2;
  /**
   * The nine colors for the night or the day theme. The theme alone decides
   * between a dark and a light ground, so the ink never flips from one cover
   * to the next; the mood of the cover only shades the ground within it.
   */
  const paint = (night: boolean) => cells.map(c => {
    const l = night
      ? (gray ? .2 + .1 * c.light : .2 + .22 * c.light - .03 * deep)
      : (gray ? .87 + .09 * c.light : .79 + .15 * Math.max(0, (c.light - .3) / .7)) - .04 * deep;
    const cap = (gray ? .012 : night ? .125 : .118 + .02 * deep) * (c.hue > 75 && c.hue < 135 ? .62 : 1);
    const chroma = Math.min(cap, c.chroma * 1.75 + .025 + (gray ? 0 : .02 * deep));
    return night && !gray ? nightColor(l, Math.max(.08, chroma), c.hue) : `oklch(${l.toFixed(3)} ${chroma.toFixed(3)} ${Math.round(c.hue)})`;
  });
  /** The nine colors of the light around the cover: the same hues, clearer than the ground. */
  const glow = (night: boolean) => cells.map(c => {
    const l = night ? .42 + .32 * c.light : .72 + .18 * c.light;
    const chroma = gray ? .014 : Math.min(night ? .19 : .15, c.chroma * 2.2 + .05);
    return night && !gray ? nightColor(l, chroma, c.hue) : `oklch(${l.toFixed(3)} ${chroma.toFixed(3)} ${Math.round(c.hue)})`;
  });
  return { hue, paint, glow, deep, gray, fromLeft: left > right };
}

const MAX_PALETTES = 48;
const palettes = new Map<string, ReturnType<typeof coverPalette>>();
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
  const palette = coverPalette(pixels);
  if (palettes.size >= MAX_PALETTES) palettes.delete(palettes.keys().next().value!);
  palettes.set(slot, palette);
  return palette;
}

// A single scalable image lets the renderer cache the composite while
// different covers fade over one another. The viewBox is in percentages.
export function paletteField(colors: string[]): string {
  const at = [6, 50, 96];
  const layers = [0, 2, 8, 6, 5, 3, 1, 7];
  let svg = '<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100" viewBox="0 0 100 100" preserveAspectRatio="none">';
  svg += `<rect width="100" height="100" fill="${colors[4]}"/>`;
  // SVG paints back to front. Each ellipse has the original 52% and 70%
  // radii, with the same hue at both stops so only opacity changes.
  for (let n = layers.length - 1; n >= 0; n--) {
    const i = layers[n]!, color = colors[i]!;
    const x = at[i % 3]! - 52, y = at[Math.floor(i / 3)]! - 70;
    svg += `<radialGradient id="g${i}"><stop stop-color="${color}"/>` +
      `<stop offset="1" stop-color="${color}" stop-opacity="0"/></radialGradient>` +
      `<rect x="${x}" y="${y}" width="104" height="140" fill="url(#g${i})"/>`;
  }
  return `url("data:image/svg+xml,${encodeURIComponent(svg + "</svg>")}") 0 0 / 100% 100% no-repeat`;
}

const SURFACE_SIZE = 64;
const MAX_FIELD_SURFACES = 20;
const fieldSurfaces = new Map<string, string>();
let surfaceCanvas: HTMLCanvasElement | undefined;
let surfaceCtx: CanvasRenderingContext2D | null | undefined;

/** Releases cached offscreen canvases and rasterized surfaces while a game runs or the app hides. */
export function releaseCoverHueMemory(): void {
  fieldSurfaces.clear();
  if (surfaceCanvas) surfaceCanvas.width = surfaceCanvas.height = 0;
  surfaceCanvas = undefined;
  surfaceCtx = undefined;
  if (sampleCanvas) sampleCanvas.width = sampleCanvas.height = 0;
  sampleCanvas = undefined;
  ctx = undefined;
}

function transparentStop(color: string): string {
  if (color.endsWith(")") && !color.includes("/")) {
    return `${color.slice(0, -1)} / 0)`;
  }
  return "transparent";
}

function renderPaletteSurface(colors: string[]): string | null {
  if (typeof document === "undefined" || colors.length < 9) return null;
  try {
    if (!surfaceCanvas || !surfaceCtx) {
      const canvas = document.createElement("canvas");
      canvas.width = SURFACE_SIZE;
      canvas.height = SURFACE_SIZE;
      const context = canvas.getContext("2d");
      if (
        !context ||
        typeof canvas.toDataURL !== "function" ||
        typeof context.createRadialGradient !== "function"
      ) {
        return null;
      }
      surfaceCanvas = canvas;
      surfaceCtx = context;
    }
    const base = colors[4]!;
    // Verify the canvas parser accepts the color format (e.g. oklch).
    surfaceCtx.fillStyle = "#010203";
    surfaceCtx.fillStyle = base;
    if (base !== "#010203" && surfaceCtx.fillStyle === "#010203") return null;
    surfaceCtx.fillRect(0, 0, SURFACE_SIZE, SURFACE_SIZE);
    const at = [6, 50, 96];
    const layers = [0, 2, 8, 6, 5, 3, 1, 7];
    const scale = SURFACE_SIZE / 100;
    for (let n = layers.length - 1; n >= 0; n--) {
      const i = layers[n]!;
      const color = colors[i]!;
      const cx = at[i % 3]! * scale;
      const cy = at[Math.floor(i / 3)]! * scale;
      surfaceCtx.save();
      surfaceCtx.translate(cx, cy);
      surfaceCtx.scale(52 * scale, 70 * scale);
      const grad = surfaceCtx.createRadialGradient(0, 0, 0, 0, 0, 1);
      grad.addColorStop(0, color);
      grad.addColorStop(1, transparentStop(color));
      surfaceCtx.fillStyle = grad;
      surfaceCtx.fillRect(-1, -1, 2, 2);
      surfaceCtx.restore();
    }
    const url = surfaceCanvas.toDataURL("image/png");
    if (!url.startsWith("data:image/png;base64,")) return null;
    return `url("${url}") 0 0 / 100% 100% no-repeat`;
  } catch {
    surfaceCanvas = undefined;
    surfaceCtx = undefined;
    return null;
  }
}

/** Rasterizes the nine-cell radial gradient field to a cached 96x96 PNG surface, falling back to SVG. */
export function paletteFieldSurface(colors: string[]): string {
  const key = colors.join("|");
  const cached = fieldSurfaces.get(key);
  if (cached) {
    fieldSurfaces.delete(key);
    fieldSurfaces.set(key, cached);
    return cached;
  }
  const rendered = renderPaletteSurface(colors);
  if (!rendered) return paletteField(colors);
  if (fieldSurfaces.size >= MAX_FIELD_SURFACES) {
    fieldSurfaces.delete(fieldSurfaces.keys().next().value!);
  }
  fieldSurfaces.set(key, rendered);
  return rendered;
}
