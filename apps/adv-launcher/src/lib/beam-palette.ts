// What Immersive takes from a cover: clean color scheme, UI accents, sunbeam
// tint and eight-by-eight spatial light regions.

import { coverScheme, readColors, redHair } from "./cover-scheme.ts";
import { clamp, mix, pixelLab, reachable, sideOf, turnTo, type Lab } from "./oklab.ts";
import type { Ray } from "./scene-field.ts";

const hueBin = (x: number, y: number) => (Math.round(Math.atan2(y, x) * 18 / Math.PI) + 36) % 36;
/** Pool adjacent hues, across the zero-degree boundary as well. */
const pooled = (bins: number[]) => bins.map((v, i) => 2 * v + bins[(i + 35) % 36]! + bins[(i + 1) % 36]!);

/** A color of the cover as it is there, and how much it counts beside the main one. */
interface Tone {
  hue: number; light: number; chroma: number; share: number;
  /** Where on the cover it is, from the top at 0 to the bottom at 1. */
  down: number;
}

const LIGHTS = 8;

/** The main color of a thumbnail, then up to two others well apart from it. */
function coverTones(pixels: Uint8ClampedArray): Tone[] {
  const side = sideOf(pixels);
  const points: { l: number; x: number; y: number; hue: number; down: number; weight: number }[] = [];
  const bins = Array<number>(36).fill(0);
  for (let i = 0; i < side * side; i++) {
    const alpha = pixels[i * 4 + 3]!;
    if (alpha < 128) continue;
    const { lightness: l, x, y } = pixelLab(pixels, i * 4);
    const chroma = Math.hypot(x, y);
    if (chroma < .03) continue;
    const hue = (Math.atan2(y, x) * 180 / Math.PI + 360) % 360;
    // Hair and skin fill much of most covers and say little about them. The scene behind them reaches the edges.
    const skin = hue > 20 && hue < 85 && chroma < .11 ? .25 : redHair(l, chroma, hue, .25);
    const edge = Math.max(Math.abs(i % side + .5 - side / 2), Math.abs(Math.floor(i / side) + .5 - side / 2)) / (side / 2);
    const weight = Math.min(chroma, .2) * skin * (.7 + .6 * edge);
    points.push({ l, x, y, hue, down: (Math.floor(i / side) + .5) / side, weight });
    bins[hueBin(x, y)]! += weight;
  }
  const scores = pooled(bins);
  const order = scores.map((_, i) => i).sort((a, b) => scores[b]! - scores[a]!);
  const top = scores[order[0]!]!;
  const tones: Tone[] = [];
  for (const i of order) {
    if (!top || tones.length === 3 || scores[i]! <= top * .12) break;
    if (tones.some((tone) => Math.abs(turnTo(tone.hue, i * 10)) < 45)) continue;
    // The ten degrees only find the color. What it looks like is the mean of the pixels that have it, the
    // vivid ones first: shadows and highlights of a color would make it dull.
    const own = points.filter((p) => Math.abs(turnTo(p.hue, i * 10)) <= 20).map((p) => ({ ...p, chroma: Math.hypot(p.x, p.y) }));
    const mean = (of: typeof own, value: (p: (typeof own)[number]) => number) => {
      let sum = 0, n = 0;
      for (const p of of) {
        sum += value(p) * p.weight * p.chroma;
        n += p.weight * p.chroma;
      }
      return n ? sum / n : 0;
    };
    if (!own.length) continue;
    const middle = mean(own, (p) => p.l);
    const near = own.filter((p) => Math.abs(p.l - middle) < .2);
    const core = near.length ? near : own;
    tones.push({
      hue: (Math.atan2(mean(core, (p) => p.y), mean(core, (p) => p.x)) * 180 / Math.PI + 360) % 360,
      light: mean(core, (p) => p.l), chroma: mean(core, (p) => p.chroma), down: mean(own, (p) => p.down), share: scores[i]! / top,
    });
  }
  return tones;
}

function nightHue(hue: number): number {
  return ((hue >= 150 || hue <= 30 ? hue : hue < 100 ? 30 + (hue - 30) * .2 : 150 - (150 - hue) * .3) + 360) % 360;
}

/**
 * The paper of a cover: how far white, gray or black carries it, from 0 to 1.
 * The edges count most, as figures stand in the middle.
 * Where the main color covers about as much, as a sky does between its clouds,
 * the picture is of that color and has no paper.
 */
function paperShare(pixels: Uint8ClampedArray, hue: number): number {
  const side = sideOf(pixels);
  let all = 0, neutral = 0, colored = 0;
  for (let i = 0; i < side * side; i++) {
    if (pixels[i * 4 + 3]! < 128) continue;
    const { lightness, x, y } = pixelLab(pixels, i * 4);
    const col = i % side, row = Math.floor(i / side);
    const weight = Math.min(col, row, side - 1 - col, side - 1 - row) < side / 8 ? 2 : 1;
    all += weight;
    // The darker a color is, the more of it still looks black.
    if (Math.hypot(x, y) >= .03 + .25 * Math.max(0, .35 - lightness)) {
      if (Math.abs(turnTo(hue, Math.atan2(y, x) * 180 / Math.PI)) < 30) colored += weight;
      continue;
    }
    neutral += weight;
  }
  if (!neutral) return 0;
  const smooth = (v: number) => v * v * (3 - 2 * v);
  return smooth(clamp((neutral / all - .28) / .22)) * (1 - smooth(clamp((colored / neutral - .72) / .23)));
}

/** The light of eight by eight regions inside `frame`. What is vivid in one leads: the plain mean of all is gray. */
function lights(pixels: Uint8ClampedArray, frame = 0) {
  const size = sideOf(pixels);
  const inner = Math.max(LIGHTS, size - 2 * frame);
  const offset = Math.floor((size - inner) / 2);
  const sums = Array.from({ length: LIGHTS * LIGHTS }, () => ({ l: 0, x: 0, y: 0, c: 0, n: 0 }));
  for (let row = offset; row < offset + inner; row++) {
    const gy = Math.floor((row - offset) * LIGHTS / inner);
    for (let col = offset; col < offset + inner; col++) {
      const i = row * size + col;
      if (pixels[i * 4 + 3]! < 128) continue;
      const { lightness, x, y } = pixelLab(pixels, i * 4);
      const sum = sums[gy * LIGHTS + Math.floor((col - offset) * LIGHTS / inner)]!;
      const chroma = Math.hypot(x, y), weight = .01 + .05 * lightness * lightness + 8 * chroma * chroma;
      sum.l += lightness * weight;
      sum.x += x * weight;
      sum.y += y * weight;
      sum.c += chroma * weight;
      sum.n += weight;
    }
  }
  return sums.map(({ l, x, y, c, n }) => ({
    light: n ? l / n : 0, chroma: n ? mix(Math.hypot(x, y), c, .6) / n : 0, hue: (Math.atan2(y, x) * 180 / Math.PI + 360) % 360,
  }));
}

function read(pixels: Uint8ClampedArray) {
  const size = sideOf(pixels);
  let seen = 0, colored = 0;
  const totals = Array.from({ length: 9 }, () => ({ l: 0, a: 0, b: 0, n: 0 }));
  for (let i = 0; i < size * size; i++) {
    if (pixels[i * 4 + 3]! < 128) continue;
    const { lightness, x, y } = pixelLab(pixels, i * 4);
    const cell = totals[Math.floor(Math.floor(i / size) * 3 / size) * 3 + Math.floor(i % size * 3 / size)]!;
    cell.l += lightness;
    cell.a += x;
    cell.b += y;
    cell.n++;
    seen++;
    if (Math.hypot(x, y) > .045) colored++;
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
  // Counted by the pixel: in the mean of a region, blue and orange make gray.
  const gray = colored < seen * .1;
  // A picture without colors goes by how light it is as a whole.
  const main: Tone = gray || !found
    ? { hue, light: cells.reduce((sum, c) => sum + c.light, 0) / 9, chroma: 0, share: 1, down: 1 }
    : found;
  /** From dull to vivid, within what covers have. */
  const vigor = (tone: Tone) => clamp((tone.chroma - .04) / .13);
  const plain = gray ? 0 : paperShare(pixels, main.hue);
  /** How colorful controls and words may be: a gray cover gets graphite. */
  const tint = gray ? .1 : .85 + .25 * vigor(main);
  /** The second color of the cover, for a small mark here and there. */
  const second = others[0] && !gray ? Math.round(others[0].hue) : hue;
  /** A color that a screen can show; it gets duller rather than turning into another hue. */
  const lab = (night: boolean, l: number, c: number, h: number): Lab => {
    const turned = (h % 360 + 360) % 360;
    const wanted = gray ? .01 : c * (!night && turned > 75 && turned < 135 ? .7 : 1);
    return reachable(l, wanted, turned);
  };
  const colors = readColors(pixels, { hue: main.hue, gray, light: cells.reduce((sum, c) => sum + c.light, 0) / 9, fromLeft: left > right });
  const mainHue = Math.round(colors.swatches[0]?.h ?? hue);
  /**
   * The light the cover gives off, region by region. Light makes the ground
   * brighter or more vivid, never both darker and duller: that looks like dirt.
   * So black gives none, and gray, hair and skin only a little white.
   */
  const glow = (night: boolean): Ray[] => {
    const regions = lights(pixels, colors.frame);
    // A pale cover shines in its own colors too, by the most vivid of them.
    const full = clamp(Math.max(...regions.map((region) => region.chroma)), .055, .1);
    const rays = regions.map(({ light, chroma, hue: own }): Ray => {
      const skin = own > 25 && own < 90 ? clamp((chroma - full * .55) / (full * .6)) : redHair(light, chroma, own, .25);
      const vivid = gray ? 0 : clamp((chroma - .02) / (full - .02)) * skin;
      // Yellow light is gold at night, and never the green of mustard.
      const at = own > 60 && own < 125 ? (night ? 60 + (own - 60) * .25 : 70 + (own - 60) * .4) : own;
      // Sunlit gold needs extra lightness by day so it stays brighter than a pale gold ground.
      const sunny = !night ? clamp(1 - Math.abs(at - 88) / 34) : 0;
      const color = night
        ? lab(night, .5 + .22 * light, vivid ? .07 + .13 * vivid : .02, vivid ? at : mainHue)
        : lab(night, mix(.94, .765 + .1 * light + .075 * sunny, vivid), vivid ? .03 + .13 * vivid : .012, vivid ? at : mainHue);
      // On its opposite a color makes gray or a third one that the cover does not have.
      const apart = gray ? 0 : clamp((Math.abs(turnTo(mainHue, own)) - 80) / 70);
      const shines = vivid * clamp((light - .1) / .2) * (1 - .6 * apart);
      return { color, strength: clamp(.05 + (night ? .22 : .4) * light * light + .9 * shines) };
    });
    // A dark cover has its light too: the brightest part of each gives all it can.
    const most = Math.max(...rays.map((ray) => ray.strength), .25);
    return rays.map(({ color, strength }) => ({ color, strength: strength / most }));
  };
  /** The beams of the night, in the color of the ground they cross. */
  const beam = gray ? undefined : plain > .5 ? `oklch(0.800 0.040 ${mainHue})` : `oklch(0.800 0.110 ${Math.round(nightHue(mainHue))})`;
  /** The colors of the ground. */
  const scheme = (night: boolean) => coverScheme(colors, night);
  // Words and controls share the main color with that ground.
  return { hue: mainHue, second, tint, scheme, glow, beam, gray, fromLeft: left > right };
}

export type BeamPalette = ReturnType<typeof read>;
/** The colors of Immersive and all that stands among them, from a thumbnail of the cover. */
export function beamPalette(pixels: Uint8ClampedArray): BeamPalette {
  return read(pixels);
}
