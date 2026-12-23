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

/** OKLab. */
export type Lab = readonly [number, number, number];

/** Where the other colors of a cover show: around these points, in parts of the ground, and how far. */
export const SPOTS = [{ x: .93, y: 1.04, reach: .56, strength: .8 }, { x: .5, y: -.12, reach: .44, strength: .68 }] as const;

export interface Ground {
  /** The main color where the light comes from, at the top left, and where it ends. */
  from: Lab;
  to: Lab;
  spots: readonly { color: Lab; strength: number }[];
}

/** Linear sRGB. */
const toLinear = ([l, a, b]: Lab): Rgb => {
  const r = (l + .3963 * a + .2158 * b) ** 3, g = (l - .1056 * a - .0639 * b) ** 3, u = (l - .0895 * a - 1.2914 * b) ** 3;
  return [4.0767 * r - 3.3077 * g + .231 * u, -1.2685 * r + 2.6098 * g - .3413 * u, -.0042 * r - .7034 * g + 1.7076 * u];
};

/** Whether an sRGB screen can show the color. */
export const shown = (color: Lab) => toLinear(color).every((v) => v > -.0005 && v < 1.0005);

const encode = (v: number) => 255 * (v <= .0031308 ? 12.92 * Math.max(0, v) : 1.055 * Math.min(1, v) ** (1 / 2.4) - .055);

/** One color carries the whole ground; the others only show through at its edges. Opaque RGBA. */
export function groundPixels({ from, to, spots }: Ground, width: number, height: number): Uint8ClampedArray {
  const out = new Uint8ClampedArray(width * height * 4);
  const fall = (count: number, at: number, reach: number, scale: number) =>
    Float64Array.from({ length: count }, (_, i) => Math.exp(-((((i + .5) / count - at) * scale / reach) ** 2)));
  const layers = spots.map(({ color, strength }, i) => {
    const { x, y, reach } = SPOTS[i]!;
    return { color, strength, chroma: Math.hypot(color[1], color[2]), across: fall(width, x, reach, 1.25), down: fall(height, y, reach, 1) };
  });
  for (let y = 0, k = 0; y < height; y++) for (let x = 0; x < width; x++, k += 4) {
    let t = Math.min(1, (x + .5) / width * .45 + (y + .5) / height * .75);
    t *= t * (3 - 2 * t);
    let l = from[0] + (to[0] - from[0]) * t, a = from[1] + (to[1] - from[1]) * t, b = from[2] + (to[2] - from[2]) * t;
    let chroma = Math.hypot(a, b);
    for (const layer of layers) {
      const w = layer.strength * layer.across[x]! * layer.down[y]!;
      l += (layer.color[0] - l) * w;
      a += (layer.color[1] - a) * w;
      b += (layer.color[2] - b) * w;
      chroma += (layer.chroma - chroma) * w;
    }
    // Colors far apart would meet in gray.
    const left = Math.hypot(a, b);
    if (left > 1e-4 && left < chroma * .72) {
      const lift = Math.min(3, chroma * .72 / left);
      a *= lift;
      b *= lift;
    }
    const [r, g, u] = toLinear([l, a, b]);
    out[k] = encode(r);
    out[k + 1] = encode(g);
    out[k + 2] = encode(u);
    out[k + 3] = 255;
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
