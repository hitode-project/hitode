// Soft color fields for small canvases the page stretches many times over.
// Layering gradients or blur steps on such a canvas rounds each of them to 8
// bits, and stretched, those errors are visible stripes. Here the whole field
// is worked out in floating point and rounded once.

export type Rgb = readonly [number, number, number];

/** What the browser makes of CSS colors, or null where it cannot tell. */
export function resolveColors(colors: readonly string[]): Rgb[] | null {
  const canvas = document.createElement("canvas");
  canvas.width = colors.length;
  canvas.height = 1;
  const ctx = canvas.getContext("2d", { willReadFrequently: true });
  if (!ctx) return null;
  // A color the canvas does not know leaves the last one in place.
  ctx.fillStyle = "#010203";
  const none = ctx.fillStyle;
  for (const [i, color] of colors.entries()) {
    ctx.fillStyle = none;
    ctx.fillStyle = color;
    if (ctx.fillStyle === none) return null;
    ctx.fillRect(i, 0, 1, 1);
  }
  const { data } = ctx.getImageData(0, 0, colors.length, 1);
  canvas.width = canvas.height = 0;
  return colors.map((_, i) => [data[i * 4]!, data[i * 4 + 1]!, data[i * 4 + 2]!]);
}

/** Centers and radii of the nine tones on the ground, in percent. */
export const FIELD_AT = [6, 50, 96] as const;
export const FIELD_RADIUS = [52, 70] as const;
/** Front to back; the middle tone fills what is left. */
export const FIELD_ORDER = [0, 2, 8, 6, 5, 3, 1, 7] as const;

/** Nine tones, row by row, that fade into one another. Opaque RGBA. */
export function fieldPixels(colors: readonly Rgb[], size: number): Uint8ClampedArray {
  const out = new Uint8ClampedArray(size * size * 4);
  // Squared distances to the three columns and rows of centers.
  const squares = (radius: number) => FIELD_AT.map((at) =>
    Float64Array.from({ length: size }, (_, i) => (((i + .5) * 100 / size - at) / radius) ** 2));
  const across = squares(FIELD_RADIUS[0]), down = squares(FIELD_RADIUS[1]);
  const layers = FIELD_ORDER.map((i) => ({ c: colors[i]!, dx: across[i % 3]!, dy: down[Math.floor(i / 3)]! })).reverse();
  const [r0, g0, b0] = colors[4]!;
  for (let y = 0, k = 0; y < size; y++) for (let x = 0; x < size; x++, k += 4) {
    let r = r0, g = g0, b = b0;
    for (const { c, dx, dy } of layers) {
      const square = dx[x]! + dy[y]!;
      if (square >= 1) continue;
      const a = 1 - Math.sqrt(square);
      r += (c[0] - r) * a;
      g += (c[1] - g) * a;
      b += (c[2] - b) * a;
    }
    out[k] = r; out[k + 1] = g; out[k + 2] = b; out[k + 3] = 255;
  }
  return out;
}

/** The normal distribution up to `x`, good to seven digits. */
function normal(x: number): number {
  const z = Math.abs(x) / Math.SQRT2, t = 1 / (1 + .3275911 * z);
  const erf = 1 - ((((1.061405429 * t - 1.453152027) * t + 1.421413741) * t - .284496736) * t + .254829592) * t * Math.exp(-z * z);
  return x < 0 ? (1 - erf) / 2 : (1 + erf) / 2;
}

/** How much of a blurred bar from `from` to `to` reaches each of `count` pixels. */
function bar(count: number, from: number, to: number, sigma: number): Float64Array {
  return Float64Array.from({ length: count }, (_, i) => normal((to - i - .5) / sigma) - normal((from - i - .5) / sigma));
}

export interface Glow { width: number; height: number; x: number; y: number; w: number; h: number; sigma: number }

/** A rectangle of three by three colors under a Gaussian blur, as straight RGBA. */
export function glowPixels(colors: readonly Rgb[], { width, height, x, y, w, h, sigma }: Glow): Uint8ClampedArray {
  const across = [0, 1, 2].map((i) => bar(width, x + i * w / 3, x + (i + 1) * w / 3, sigma));
  const down = [0, 1, 2].map((j) => bar(height, y + j * h / 3, y + (j + 1) * h / 3, sigma));
  // Each row of colors is spread sideways once, then the rows are mixed.
  const rows = [0, 1, 2].map((j) => {
    const line = new Float64Array(width * 3);
    for (let col = 0; col < width; col++) for (let c = 0; c < 3; c++) {
      line[col * 3 + c] = across[0]![col]! * colors[j * 3]![c]! + across[1]![col]! * colors[j * 3 + 1]![c]! + across[2]![col]! * colors[j * 3 + 2]![c]!;
    }
    return line;
  });
  const cover = across[0]!.map((v, i) => v + across[1]![i]! + across[2]![i]!);
  const [top, middle, bottom] = rows as [Float64Array, Float64Array, Float64Array];
  const out = new Uint8ClampedArray(width * height * 4);
  for (let row = 0, k = 0; row < height; row++) {
    const t = down[0]![row]!, m = down[1]![row]!, b = down[2]![row]!;
    for (let col = 0; col < width; col++, k += 4) {
      const a = cover[col]! * (t + m + b);
      if (a < 1e-4) continue;
      const at = col * 3;
      for (let c = 0; c < 3; c++) out[k + c] = (top[at + c]! * t + middle[at + c]! * m + bottom[at + c]! * b) / a;
      out[k + 3] = a * 255;
    }
  }
  return out;
}
