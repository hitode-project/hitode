// OKLab and the few steps of arithmetic that all colors taken from covers share.

export type Lab = readonly [number, number, number];
type Rgb = readonly [number, number, number];

export const clamp = (v: number, from = 0, to = 1) => Math.min(to, Math.max(from, v));
export const mix = (from: number, to: number, part: number) => from + (to - from) * part;
/** Slow at both ends. */
export const ease = (t: number) => t * t * (3 - 2 * t);
/** The angle from one hue to another, the short way round. */
export const turnTo = (from: number, to: number) => ((to - from) % 360 + 540) % 360 - 180;

/** Linear sRGB. */
export const toLinear = ([l, a, b]: Lab): Rgb => {
  const r = (l + .3963 * a + .2158 * b) ** 3, g = (l - .1056 * a - .0639 * b) ** 3, u = (l - .0895 * a - 1.2914 * b) ** 3;
  return [4.0767 * r - 3.3077 * g + .231 * u, -1.2685 * r + 2.6098 * g - .3413 * u, -.0042 * r - .7034 * g + 1.7076 * u];
};

/** Whether an sRGB screen can show the color. */
export const shown = (color: Lab) => toLinear(color).every((v) => v > -.0005 && v < 1.0005);

/** How well one color can be read on the other, as WCAG counts it. */
export function contrast(one: Lab, other: Lab): number {
  const light = (color: Lab) => {
    const [r, g, b] = toLinear(color);
    return .2126 * clamp(r) + .7152 * clamp(g) + .0722 * clamp(b) + .05;
  };
  const [a, b] = [light(one), light(other)];
  return Math.max(a, b) / Math.min(a, b);
}

/** One channel of linear sRGB as a byte. */
export const encode = (v: number) => 255 * (v <= .0031308 ? 12.92 * Math.max(0, v) : 1.055 * Math.min(1, v) ** (1 / 2.4) - .055);

/** The color for an sRGB screen: out of its reach it gets duller rather than turning into another hue. */
export function reachable(l: number, chroma: number, hue: number): Lab {
  const angle = hue * Math.PI / 180, x = Math.cos(angle), y = Math.sin(angle);
  if (shown([l, chroma * x, chroma * y])) return [l, chroma * x, chroma * y];
  let lo = 0, hi = chroma;
  for (let i = 0; i < 12; i++) {
    const mid = (lo + hi) * .5;
    if (shown([l, mid * x, mid * y])) lo = mid;
    else hi = mid;
  }
  return [l, lo * x, lo * y];
}

// Exact 8-bit sRGB transfer curve, shared by all cover samples.
const linear = Float64Array.from({ length: 256 }, (_, x) =>
  x <= 10 ? x / 3294.6 : ((x / 255 + 0.055) / 1.055) ** 2.4,
);

export function pixelLab(pixels: Uint8ClampedArray, i: number) {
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

/** Covers are read as square thumbnails. */
export const sideOf = (pixels: Uint8ClampedArray) => Math.round(Math.sqrt(pixels.length / 4));
