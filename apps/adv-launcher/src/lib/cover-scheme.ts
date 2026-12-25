// The colors of the ground under the sunbeams of Immersive. A cover only says which part of the color
// wheel is meant; the page takes the clean color nearest to it, because the
// pixels themselves, spread over a whole screen, look like mud.

import { clamp, contrast, mix, pixelLab, reachable, sideOf, turnTo, type Lab } from "./oklab.ts";

export interface Shade { h: number; l: number; c: number }

export interface Scheme {
  night: boolean;
  gray: boolean;
  /** Share of white/light-paper background around the rim (0..1), lifting daytime pastel grounds. */
  paper?: number;
  main: Shade;
  /** The second color of the cover, or the main one, a little lighter. */
  other: Shade;
  two: boolean;
  /** The second color lies above the main one. */
  above: boolean;
  /** Which way the beams lean, and the ground with them. */
  slant: 1 | -1;
  /** By day a dark cover goes from pale through its one color down to its black. */
  deep: { peak: Shade; floor: { h: number; c: number } } | undefined;
  /** The button that matters gets the color most unlike the page, if the cover has one. */
  accent: { fill: string; ink: string } | undefined;
}

// Hue on the cover, then hue, lightness and chroma on the page by day and by night. In between it is
// interpolated, so two covers of one family still differ. Yellow has no dark form: at night it is amber.
const CLEAN = [
  [0, 2, .76, .15, 5, .38, .14], [20, 18, .665, .17, 18, .37, .15], [35, 33, .715, .16, 25, .38, .145], [50, 50, .785, .145, 34, .41, .125],
  [70, 72, .83, .15, 48, .44, .105], [90, 84, .87, .15, 56, .45, .095], [112, 90, .885, .15, 60, .45, .09], [124, 140, .86, .13, 152, .39, .09],
  [140, 150, .81, .14, 156, .38, .09], [165, 168, .81, .12, 170, .38, .08], [190, 196, .8, .11, 198, .38, .075], [220, 226, .79, .125, 230, .38, .09],
  [250, 248, .74, .15, 253, .38, .125], [270, 271, .69, .155, 270, .36, .15], [300, 300, .72, .15, 300, .37, .14], [330, 335, .75, .16, 338, .38, .14],
  [360, 362, .76, .15, 365, .38, .14],
] as const;

/** The clean color nearest to one of the cover. */
export function cleanShade(tone: Shade, night: boolean): Shade {
  const hue = (tone.h % 360 + 360) % 360, i = CLEAN.findIndex((row, k) => k > 0 && hue <= row[0]);
  const from = CLEAN[i - 1]!, to = CLEAN[i]!, part = (hue - from[0]) / (to[0] - from[0]);
  const at = (k: 1 | 2 | 3 | 4 | 5 | 6) => mix(from[k], to[k], part);
  // Its own lightness and vividness still count, only within what stays clean.
  const l = at(night ? 5 : 2) + clamp(tone.l - .6, -.25, .25) * (night ? .12 : .2);
  const c = at(night ? 6 : 3) * mix(.8, 1.05, clamp((tone.c - .05) / .1));
  return { h: at(night ? 4 : 1) % 360, l, c };
}

interface Swatch extends Shade {
  /** Its part of the cover, and of the weight of all colors. */
  area: number; share: number;
  /** It is spread over the cover. A logo is vivid but small. */
  wide: boolean;
  /** Its place from the top at 0 to the bottom at 1. */
  y: number;
}
/** What a scheme needs to know about a cover; the pixels are not kept. */
export interface CoverColors {
  hue: number;
  gray: boolean;
  dark: boolean;
  slant: 1 | -1;
  /** How light the edge of the cover is, where it meets the page. */
  rim: number;
  /** How much of the cover and its rim is clean white paper (0..1). */
  paper?: number;
  /** Plain uniform border width stripped from the edges. */
  frame?: number;
  swatches: Swatch[];
  /** Every vivid color that fills enough of the cover for the button. */
  vivid: (Shade & { area: number })[];
  gold: Shade | undefined;
}

const PARTS = 8;
/** Skin and hair are on every cover and say nothing about this one; sunlit gold above ~70deg is kept. */
export const isSkinTone = (h: number, c: number) => h > 22 && h < 74 && c < (h > 64 ? .085 : .115);
const skin = ({ h, c }: Shade) => isSkinTone(h, c);
/** Brown hair with a touch of red is as dull as skin, only its hue is that of pink. It is dark, blossoms are light. */
export const redHair = (l: number, chroma: number, hue: number, least: number) =>
  hue > 335 || hue <= 25 ? mix(least, 1, Math.max(clamp((chroma - .06) / .04), clamp((l - .6) / .12))) : 1;

export function readColors(pixels: Uint8ClampedArray, cover: { hue: number; gray: boolean; light: number; fromLeft: boolean }): CoverColors {
  const size = sideOf(pixels), count = size * size;
  const at = (row: number, col: number) => pixelLab(pixels, (row * size + col) * 4);
  const ring = (d: number) => {
    const out = [];
    for (let k = d; k < size - d; k++) out.push(at(d, k), at(size - 1 - d, k), at(k, d), at(k, size - 1 - d));
    return out;
  };
  const lightness = (of: { lightness: number }[]) => of.reduce((sum, p) => sum + p.lightness, 0) / of.length;
  // A plain frame around the picture is no part of it.
  let frame = 0;
  const maxFrame = Math.min(5, Math.floor(size / 8));
  for (; frame < maxFrame; frame++) {
    const edge = ring(frame), mean = lightness(edge);
    if (edge.some((p) => Math.abs(p.lightness - mean) > .09 || Math.hypot(p.x, p.y) > .05)) break;
  }
  const rimRings = Math.min(5, Math.max(1, Math.floor((size - 2 * frame) / 4)));
  const rimSamples = Array.from({ length: rimRings }, (_, d) => d).flatMap((d) => ring(frame + d));
  const rim = lightness(rimSamples);
  const whiteRim = rimSamples.filter((p) => p.lightness > .89 && Math.hypot(p.x, p.y) < .032).length / Math.max(1, rimSamples.length);
  const paper = clamp((whiteRim - .22) / .42) * clamp((rim - .72) / .18);
  const colors: CoverColors = {
    hue: cover.hue, gray: cover.gray, dark: cover.light <= .44, slant: cover.fromLeft ? -1 : 1, rim, paper, frame,
    swatches: [], vivid: [], gold: undefined,
  };
  if (cover.gray) return colors;

  type Point = Shade & { weight: number; part: number };
  const all: Point[] = [];
  const edgeBand = Math.max(3, Math.round(size * 7 / 48));
  for (let i = 0; i < count; i++) {
    if (pixels[i * 4 + 3]! < 128) continue;
    const { lightness: l, x, y } = pixelLab(pixels, i * 4), c = Math.hypot(x, y), h = (Math.atan2(y, x) * 180 / Math.PI + 360) % 360;
    const col = i % size, row = Math.floor(i / size), part = Math.floor(row * PARTS / size) * PARTS + Math.floor(col * PARTS / size);
    if (c < .045 || l < .16) continue;
    // The rim, where the cover meets the page, counts for more than the middle.
    const depth = Math.min(col, row, size - 1 - col, size - 1 - row) - frame;
    const weight = c * c * (skin({ h, l, c }) ? .12 : redHair(l, c, h, .12)) * (depth < 0 ? 0 : depth < edgeBand ? 1 : .3);
    all.push({ l, c, h, weight, part });
  }
  const byChroma = (a: Shade, b: Shade) => a.c - b.c;
  const within = (points: Point[], hue: number, reach: number) => points.filter((p) => Math.abs(turnTo(hue, p.h)) < reach);

  // Each swatch is a pixel that the cover really has: the mean of a many-colored picture is gray.
  const total = all.reduce((sum, p) => sum + p.weight, 0), found: (Shade & { share: number })[] = [];
  for (let rest = all; found.length < 4 && rest.length;) {
    const bins = Array<number>(36).fill(0);
    for (const p of rest) bins[Math.floor(p.h / 10) % 36]! += p.weight;
    const heat = bins.map((v, k) => bins[(k + 35) % 36]! * .7 + v + bins[(k + 1) % 36]! * .7);
    const near = within(rest, heat.indexOf(Math.max(...heat)) * 10 + 5, 16).sort(byChroma);
    const share = near.reduce((sum, p) => sum + p.weight, 0) / total;
    if (!near.length || !(share >= .045)) break;
    const { h, l, c } = near[Math.floor(near.length * .7)]!;
    found.push({ h, l, c, share });
    rest = rest.filter((p) => Math.abs(turnTo(h, p.h)) > 34);
  }
  if (found.length) {
    // The swatch of the main color comes first, but a small or narrow shadow patch does not displace a wide primary swatch.
    const away = found.map((tone) => Math.abs(turnTo(cover.hue, tone.h))), first = away.indexOf(Math.min(...away));
    const wideEnough = (tone: Shade) => {
      const own = within(all, tone.h, 26);
      const counts = Array<number>(PARTS * PARTS).fill(0);
      for (const p of own) counts[p.part]!++;
      const minCell = Math.floor(count / (PARTS * PARTS) * 5 / 36);
      return own.length > count * .045 && counts.filter((v) => v > minCell).length > 5;
    };
    if (first > 0 && found[first]!.share * 3 >= found[0]!.share && (!wideEnough(found[0]!) || wideEnough(found[first]!))) {
      found.unshift(...found.splice(first, 1));
    }
    if (skin(found[0]!)) found[0]!.h = cover.hue;
  }
  const spread = (points: Point[]) => {
    const counts = Array<number>(PARTS * PARTS).fill(0);
    for (const p of points) counts[p.part]!++;
    return counts;
  };
  const cellMin = Math.floor(count / (PARTS * PARTS) * 5 / 36);
  colors.swatches = found.map((tone) => {
    const own = within(all, tone.h, 26);
    let y = 0, n = 1e-9;
    for (const p of own) {
      y += (Math.floor(p.part / PARTS) + .5) / PARTS * p.weight;
      n += p.weight;
    }
    return { ...tone, area: own.length / count, wide: own.length > count * .045 && spread(own).filter((v) => v > cellMin).length > 5, y: y / n };
  });
  for (let k = 0; k < 36; k++) {
    const middle = k * 10 + 5;
    const strong = within(all, middle, 18).filter((p) => p.c > .075).sort(byChroma);
    if (strong.length > count * .045 && new Set(strong.map((p) => p.part)).size > 6) {
      const { h, l, c } = strong[Math.floor(strong.length * .8)]!;
      colors.vivid.push({ h, l, c, area: strong.length / count });
    }
  }
  // The gold of a dark cover, where it is more than a face or some hair.
  const golden = all.filter((p) => p.h > 52 && p.h < 100 && p.l > .4).sort(byChroma);
  if (golden.length > count * .1) {
    const { h, l, c } = golden[Math.floor(golden.length * .75)]!;
    colors.gold = { h, l, c };
  }
  return colors;
}

const css = ([l, a, b]: Lab) => `oklab(${l.toFixed(3)} ${a.toFixed(3)} ${b.toFixed(3)})`;
/** The colors for one theme. */
export function coverScheme(colors: CoverColors, night: boolean): Scheme {
  const { gray, swatches } = colors;
  const golden = (tone: Shade) => tone.h > 58 && tone.h < 126;
  // At night a cover of gold gives the page its next color, if it has one.
  const first = swatches[0], cool = night && first && golden(first) ? swatches.find((tone) => tone.wide && !golden(tone)) : undefined;
  const base: Swatch = cool ?? first ?? { h: colors.hue, c: 0, l: .6, y: .5, share: 1, area: 0, wide: false };
  const away = (tone: Shade) => Math.abs(turnTo(base.h, tone.h));
  // A scarf or a ribbon is not a second color of the cover. The farther it is from the main color, the more of
  // the cover it has to fill before the page turns to it.
  const second = swatches.filter((tone) => tone !== base && !skin(tone) && tone.wide && tone.area >= .08 + .0008 * Math.max(0, away(tone) - 40)
    && away(tone) >= 25 && away(tone) <= 105 && (!night || tone.h <= 45 || tone.h >= 150) && !(tone.h > 75 && tone.h < 135))
    .sort((a, b) => b.share - a.share)[0];
  const shade = (tone: Shade): Shade =>
    // A gray cover goes by how light it is.
    gray ? { h: colors.hue, l: night ? (colors.dark ? .28 : .34) : clamp(mix(.7, colors.rim * .5 + .38, .4), .66, .84), c: 0 }
      // With no other color it is black and gold: the page is near black, and only the button is gold.
      : night && golden(tone) ? { h: 70, l: .255, c: .022 }
        : cleanShade(tone, night);
  const main = shade(base);
  let other: Shade = { ...main, l: main.l + (night ? -.09 : .09), c: main.c * .85 };
  if (second) {
    const clean = shade(second);
    other = { ...clean, c: Math.min(clean.c, second.c * 1.3 + .015) };
  }

  let deep: Scheme["deep"];
  if (!night && colors.dark) {
    const light = colors.gold && first && Math.abs(turnTo(first.h, colors.gold.h)) < 75 ? colors.gold : first;
    if (light) {
      // On the way down to black a color has to stay deep, or it is only pink; gold alone has to stay light.
      const gold = clamp(1 - Math.abs(light.h - 80) / 40), clean = cleanShade({ ...light, l: .6 }, false);
      deep = { peak: { h: clean.h, l: mix(.57, clean.l, gold), c: mix(.2, clean.c, gold) }, floor: { h: base.h, c: Math.min(.07, base.c * .5) } };
    } else deep = { peak: { h: colors.hue, l: .6, c: 0 }, floor: { h: colors.hue, c: 0 } };
  }

  return {
    night, gray, paper: colors.paper ?? 0, main, other, two: !!second, above: !!second && second.y < base.y, slant: colors.slant, deep,
    accent: gray ? undefined : accent(colors, base, second, night),
  };
}

function accent({ vivid }: CoverColors, base: Shade, second: Shade | undefined, night: boolean): Scheme["accent"] {
  const apart = (tone: Shade) => Math.min(...[base, second].map((of) => (of ? Math.abs(turnTo(of.h, tone.h)) : 180)));
  const score = (tone: Shade & { area: number }) => tone.c * Math.sqrt(tone.area) * clamp(apart(tone) / 90);
  let pick: Shade | undefined = vivid.filter((tone) => tone.c > .1 && apart(tone) > 55 && !(tone.h > 100 && tone.h < 165))
    .sort((a, b) => score(b) - score(a))[0];
  // An olive button would undo a page of gold: there both are gold.
  if (!pick && base.h > 66 && base.h < 124) pick = { h: 85, c: .15, l: .85 };
  if (!pick) return;
  const gold = clamp(1.3 - Math.abs(pick.h - 85) / 28);
  const c = night ? .11 + .04 * gold : mix(clamp(pick.c * 1.25, .13, .18), .165, gold);
  const white: Lab = [1, 0, 0], black = reachable(.25, .05, pick.h);
  // Orange lies between the two inks: it gets lighter until the dark one can be read.
  let l = night ? .85 : mix(.52, .86, gold), fill = gold > .5 ? reachable(night ? .88 : .87, .168, 90) : reachable(l, c, pick.h);
  while (l < .9 && Math.max(contrast(fill, white), contrast(fill, black)) < 4.6) fill = reachable(l += .01, c, pick.h);
  return { fill: css(fill), ink: contrast(fill, white) >= 4.5 ? "white" : css(black) };
}
