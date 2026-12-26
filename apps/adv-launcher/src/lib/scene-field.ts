// Soft color fields for small canvases the page stretches many times over.
// Layering gradients or blur steps on such a canvas rounds each of them to 8
// bits, and stretched, those errors are visible stripes. Here the whole field
// is worked out in floating point in OKLab/OKLCH and rounded once.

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

/**
 * The soft ambient ground for Glow, Type and the launch backdrop: full color
 * blooms around the cover and softens towards the words, without the hard
 * diagonal cut of the sunbeams. Hue turns along the short arc in OKLCH and
 * every pixel is gamut-mapped so wide hue pairs never go gray or clip.
 */
export function ambientPixels(scheme: Scheme, upright: boolean, calm: boolean, width: number, height: number): Uint8ClampedArray {
  const { night, gray, main, other, two, above, deep, paper = 0 } = scheme;
  const turn = turnTo(main.h, other.h);
  const harmony = two ? 1 - .74 * clamp((Math.abs(turn) - 62) / 38) : 1;
  const aspect = clamp(upright ? height / width : width / height, .75, 2.1);
  const xScale = Math.min(1.35, aspect * .72);
  const wordL = night ? .21 : .962;
  const wordC = gray ? .008 : night ? Math.min(.042, main.c * .38) : Math.min(.02, main.c * (.16 - .07 * paper));
  const auraU = two ? (above ? .62 : .9) : .84;
  const auraV = two ? (above ? .08 : .94) : .16;
  return each(width, height, (x, y, paint) => {
    const u = upright ? 1 - y : x, v = upright ? x : y;
    const flow = ease(clamp((u - .06) / .88));
    const bloom = Math.exp(-((((u - .84) * xScale) ** 2 + (v - .46) ** 2) / (.74 ** 2)));
    const over = clamp(.62 * flow + .38 * bloom);
    if (deep) {
      // By day a dark cover stays clean pale behind the entire left copy column,
      // then glides through a restrained highlight into its dark floor without a muddy ochre ridge.
      const t = clamp((over - .4) / .58);
      const first = ease(clamp(t / .54)), then = ease(clamp((t - .32) / .68));
      const floorL = calm ? .24 : .2;
      const ochreGuard = 1 - .34 * clamp(1 - Math.abs(turnTo(deep.peak.h, 76)) / 38);
      const peakC = deep.peak.c * (calm ? .56 : .68) * ochreGuard;
      const peakL = mix(deep.peak.l, .68, .28);
      paint(
        mix(mix(.965, peakL, first), floorL, then),
        gray ? .008 : mix(mix(.012, peakC, first), deep.floor.c * .85, then),
        deep.peak.h + turnTo(deep.peak.h, deep.floor.h) * Math.min(1, then * 2.2) ** .8,
      );
      return;
    }
    const vy = two ? (above ? 1 - v : v) : 1 - v;
    const side = ease(clamp((vy - .12) / .82));
    const aura = Math.exp(-((((u - auraU) * xScale) ** 2 + (v - auraV) ** 2) / (.64 ** 2)));
    const mixOther = clamp((calm ? .52 : .8 * harmony) * (.45 * side * over + .55 * aura));
    const hue = main.h + turn * mixOther;
    const targetL = mix(main.l, other.l, mixOther);
    const quiet = 1 - .92 * mixOther * (1 - mixOther) * clamp((Math.abs(turn) - 38) / 48);
    const targetC = mix(main.c, other.c, mixOther) * quiet;
    // Without sunbeams on top, lift deep daytime coral/indigo tones slightly and
    // let white-paper covers breathe on an airy, delicately tinted ground.
    const liftedDayL = Math.max(targetL, .745 + .35 * Math.max(0, targetL - .66));
    const coverL = night ? targetL : mix(liftedDayL, .915, calm ? .3 : .2 + .46 * paper);
    const coverC = gray ? .008 : targetC * (night ? (calm ? .82 : .94) : (calm ? .76 : .86 - .34 * paper));
    paint(mix(wordL, coverL, over), gray ? .008 : mix(wordC, coverC, over ** .88), hue);
  });
}

/** The normal distribution up to `x`, good to seven digits. */
function normal(x: number): number {
  const z = Math.abs(x) / Math.SQRT2, t = 1 / (1 + .3275911 * z);
  const erf = 1 - ((((1.061405429 * t - 1.453152027) * t + 1.421413741) * t - .284496736) * t + .254829592) * t * Math.exp(-z * z);
  return x < 0 ? (1 - erf) / 2 : (1 + erf) / 2;
}

/** Adjacent regions have one shared edge. Evaluate its blur once per pixel. */
function bars(count: number, start: number, span: number, side: number, sigma: number): Float64Array[] {
  const result: Float64Array[] = [];
  const left = new Float64Array(count);
  for (let i = 0; i < count; i++) left[i] = normal((start - i - .5) / sigma);
  for (let j = 1; j <= side; j++) {
    const to = start + j * span / side;
    const band = new Float64Array(count);
    for (let i = 0; i < count; i++) {
      const right = normal((to - i - .5) / sigma);
      band[i] = right - left[i]!;
      left[i] = right;
    }
    result.push(band);
  }
  return result;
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
export function rayPixels(
  rays: readonly Ray[],
  { width, height, x, y, w, h, falloff, gain = 1 }: RayArea,
  out: Uint8ClampedArray = new Uint8ClampedArray(width * height * 4),
): Uint8ClampedArray {
  const side = Math.round(Math.sqrt(rays.length));
  // Keep the horizontally blurred rows and their vertical weights. Accumulate
  // one scanline at a time in the original order, still at double precision.
  const layers: { line: Float64Array; weights: Float64Array }[] = [];
  for (const { sigma, share } of falloff) {
    const across = bars(width, x, w, side, sigma);
    const down = bars(height, y, h, side, sigma);
    for (let j = 0; j < side; j++) {
      const line = new Float64Array(width * 5);
      for (let i = 0; i < side; i++) {
        const { color, strength } = rays[j * side + i]!, band = across[i]!, chroma = Math.hypot(color[1], color[2]);
        for (let col = 0; col < width; col++) {
          const part = band[col]! * share * strength;
          for (let c = 0; c < 3; c++) line[col * 5 + c]! += part * color[c]!;
          line[col * 5 + 3]! += part;
          line[col * 5 + 4]! += part * chroma;
        }
      }
      layers.push({ line, weights: down[j]! });
    }
  }
  const sum = new Float64Array(width * 5);
  for (let row = 0, k = 0; row < height; row++) {
    sum.fill(0);
    for (const { line, weights } of layers) {
      const part = weights[row]!;
      if (part < 1e-6) continue;
      for (let i = 0; i < line.length; i++) sum[i]! += line[i]! * part;
    }
    for (let i = 0; i < sum.length; i += 5, k += 4) {
      const a = sum[i + 3]!;
      if (a < 1e-4) {
        out[k] = out[k + 1] = out[k + 2] = out[k + 3] = 0;
        continue;
      }
      // Colors far apart would meet in gray; avoid inventing hues through cancellation.
      const left = Math.hypot(sum[i + 1]!, sum[i + 2]!);
      const lift = left > 1e-4 ? Math.min(1.28, Math.max(1, .82 * sum[i + 4]! / left)) / a : 1 / a;
      const [r, g, u] = toLinear([sum[i]! / a, sum[i + 1]! * lift, sum[i + 2]! * lift]);
      out[k] = encode(r);
      out[k + 1] = encode(g);
      out[k + 2] = encode(u);
      out[k + 3] = 255 * (1 - (1 - Math.min(1, a)) ** gain);
    }
  }
  return out;
}
