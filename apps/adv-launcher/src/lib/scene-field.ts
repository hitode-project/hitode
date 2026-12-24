// The ground under the sunbeams, worked out in floating point for a small canvas that
// the page stretches. See smooth-field.ts for why.

import type { Scheme } from "./cover-scheme.ts";
import { clamp, ease, encode, mix, reachable, toLinear, turnTo, type Lab } from "./oklab.ts";

type Paint = (l: number, chroma: number, hue: number) => void;
function each(width: number, height: number, draw: (u: number, v: number, paint: Paint) => void): Uint8ClampedArray {
  const out = new Uint8ClampedArray(width * height * 4);
  let k = 0;
  const paint: Paint = (l, chroma, hue) => {
    const [r, g, b] = toLinear(reachable(l, chroma, hue));
    out[k] = encode(r);
    out[k + 1] = encode(g);
    out[k + 2] = encode(b);
    out[k + 3] = 255;
  };
  for (let row = 0; row < height; row++) for (let col = 0; col < width; col++, k += 4) draw((col + .5) / width, (row + .5) / height, paint);
  return out;
}

/**
 * The ground of the beams: full color around the cover, which grows light, by
 * night dark, towards the words, on the slant of the beams. Along the cover
 * the hue turns to the second color on the way round the wheel, so no gray
 * lies between them. `upright`: the cover stands above the words, not beside.
 */
export function slantPixels(scheme: Scheme, upright: boolean, width: number, height: number): Uint8ClampedArray {
  const { night, gray, main, other, above, slant, deep } = scheme;
  const top = above ? other : main, bottom = above ? main : other, turn = turnTo(top.h, bottom.h);
  const late = (t: number) => t * t * t * (t * (6 * t - 15) + 10);
  return each(width, height, (x, y, paint) => {
    const u = upright ? 1 - y : x, v = upright ? x : y;
    const across = u + (v - .5) * slant * .24;
    if (deep) {
      // Pale, then the pure color, then nearly black; it starts only where the words end.
      const t = clamp((across - .27) / .66), first = ease(clamp(t / .56)), then = ease(clamp((t - .36) / .64));
      paint(mix(mix(.965, deep.peak.l, first), .2, then), gray ? .008 : mix(mix(.014, deep.peak.c, first ** .9), deep.floor.c, then),
        deep.peak.h + turnTo(deep.peak.h, deep.floor.h) * Math.min(1, then * 2.2) ** .8);
      return;
    }
    const down = ease(clamp(above ? v / .7 : (v - .3) / .7));
    const over = late(clamp((across - .12) / .82)) * .9 + ease(clamp((u - .3) / .7)) * .1;
    // Halfway between two colors far apart lies a third one, which stays quiet.
    const vivid = mix(top.c, bottom.c, down) * (1 - 1.1 * down * (1 - down) * clamp((Math.abs(turn) - 40) / 50));
    paint(mix(night ? .2 : .965, mix(top.l, bottom.l, down), over), gray ? .008 : mix(night ? Math.min(.04, top.c) : .018, vivid, over ** .85), top.h + turn * down);
  });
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

export interface RayArea {
  width: number; height: number; x: number; y: number; w: number; h: number;
  /** How the light falls off: blurs of these widths, whose shares make one. */
  falloff: readonly { sigma: number; share: number }[];
  /** Above 1, the light is full close by and still runs out as evenly. */
  gain?: number;
}

/** One region of what shines, and how strongly it does. */
export interface Ray { color: Lab; strength: number }

/** A rectangle of as many regions across as down, blurred and mixed in OKLab, as straight RGBA. */
export function rayPixels(rays: readonly Ray[], { width, height, x, y, w, h, falloff, gain = 1 }: RayArea): Uint8ClampedArray {
  const side = Math.round(Math.sqrt(rays.length)), each = Array.from({ length: side }, (_, i) => i);
  // Color times cover, and the cover alone, summed over the blurs.
  const sum = new Float64Array(width * height * 5);
  for (const { sigma, share } of falloff) {
    const across = each.map((i) => bar(width, x + i * w / side, x + (i + 1) * w / side, sigma));
    const down = each.map((j) => bar(height, y + j * h / side, y + (j + 1) * h / side, sigma));
    for (const j of each) {
      // Each row of regions is spread sideways once, then down the picture.
      const line = new Float64Array(width * 5);
      for (const i of each) {
        const { color, strength } = rays[j * side + i]!, bars = across[i]!, chroma = Math.hypot(color[1], color[2]);
        for (let col = 0; col < width; col++) {
          const part = bars[col]! * share * strength;
          for (let c = 0; c < 3; c++) line[col * 5 + c]! += part * color[c]!;
          line[col * 5 + 3]! += part;
          line[col * 5 + 4]! += part * chroma;
        }
      }
      for (let row = 0; row < height; row++) {
        const part = down[j]![row]!;
        if (part < 1e-6) continue;
        for (let k = 0, at = row * width * 5; k < line.length; k++, at++) sum[at]! += line[k]! * part;
      }
    }
  }
  const out = new Uint8ClampedArray(width * height * 4);
  for (let i = 0, k = 0; i < sum.length; i += 5, k += 4) {
    const a = sum[i + 3]!;
    if (a < 1e-4) continue;
    // Colors far apart would meet in gray.
    const left = Math.hypot(sum[i + 1]!, sum[i + 2]!), lift = left > 1e-6 ? Math.min(2.5, Math.max(1, .85 * sum[i + 4]! / left)) / a : 0;
    const [r, g, u] = toLinear([sum[i]! / a, sum[i + 1]! * lift, sum[i + 2]! * lift]);
    out[k] = encode(r);
    out[k + 1] = encode(g);
    out[k + 2] = encode(u);
    out[k + 3] = 255 * (1 - (1 - Math.min(1, a)) ** gain);
  }
  return out;
}
