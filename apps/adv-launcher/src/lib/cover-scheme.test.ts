import assert from "node:assert/strict";
import test from "node:test";
import { beamPalette } from "./beam-palette.ts";
import { cleanShade, coverScheme, type CoverColors } from "./cover-scheme.ts";
import { encode, reachable, shown, toLinear, turnTo } from "./oklab.ts";
import { rayPixels, slantPixels, ambientPixels } from "./scene-field.ts";

const size = 48;
type Paint = readonly [l: number, c: number, h: number];
/** A cover whose pixels `color` gives by their place from 0 to 1. */
function cover(color: (x: number, y: number) => Paint) {
  const out = new Uint8ClampedArray(size * size * 4);
  for (let i = 0; i < size * size; i++) {
    const rgb = toLinear(reachable(...color((i % size + .5) / size, (Math.floor(i / size) + .5) / size))).map(encode);
    out.set([...rgb, 255], i * 4);
  }
  return beamPalette(out);
}
const near = (a: number, b: number, by: number) => assert.ok(Math.abs(turnTo(a, b)) <= by, `${a} is not near ${b}`);
const WHITE: Paint = [.97, .005, 90], BLUE: Paint = [.6, .15, 250], RED: Paint = [.55, .18, 25], GOLD: Paint = [.82, .15, 88];
const at = (pixels: Uint8ClampedArray, x: number, y: number) => pixels.slice((y * 80 + x) * 4, (y * 80 + x) * 4 + 3);

test("every hue has a clean color that a screen can show", () => {
  for (let h = 0; h <= 360; h++) for (const night of [false, true]) {
    const { l, c, h: hue } = cleanShade({ h, l: .6, c: .15 }, night), next = cleanShade({ h: h + 1, l: .6, c: .15 }, night);
    assert.ok(shown(reachable(l, c, hue)));
    assert.ok(night ? l < .47 : l > .64, `${h}`);
    // Between yellow or amber and green lies olive, which is crossed as fast as can be; elsewhere hues move gently.
    if (h < 112 || h >= 124) assert.ok(Math.abs(turnTo(hue, next.h)) < 5, `${h} jumps`);
    if (c > .1 && night) assert.ok(hue < 62 || hue > 150 || h > 112 && h < 124, `${h} is olive`);
  }
});

test("the theme alone decides between light and dark", () => {
  for (const palette of [cover(() => BLUE), cover(() => RED), cover(() => GOLD), cover(() => WHITE), cover(() => [.2, .04, 20])]) {
    for (const night of [false, true]) {
      const scheme = palette.scheme(night);
      const words = at(slantPixels(scheme, false, 80, 50), 4, 25);
      assert.ok(night ? Math.max(...words) < 90 : Math.min(...words) > 200, `${words}`);
    }
  }
});

test("a small patch is not the second color, half of the cover is", () => {
  assert.equal(cover((x, y) => (y > .4 && y < .5 && x < .5 ? [.6, .2, 330] : BLUE)).scheme(false).two, false);
  const scheme = cover((_, y) => (y < .5 ? BLUE : [.6, .18, 320])).scheme(false);
  assert.equal(scheme.two, true);
});

test("dull red hair does not make a page pink", () => {
  const scheme = cover((x, y) => (x > .3 && x < .7 && y < .8 ? [.4, .055, 10] : x < .2 ? BLUE : WHITE)).scheme(false);
  near(scheme.main.h, 248, 12);
});

test("gold has no dark form", () => {
  const night = cover(() => GOLD).scheme(true);
  assert.ok(night.main.l < .3 && night.main.c < .03);
  assert.ok(night.accent);
  near(cover((x) => (x < .6 ? GOLD : BLUE)).scheme(true).main.h, 253, 12);
});

test("only a dark cover by day goes down to black", () => {
  const dark = cover((x) => (x < .3 ? RED : [.12, .01, 20]));
  assert.ok(dark.scheme(false).deep);
  assert.equal(dark.scheme(true).deep, undefined);
  assert.equal(cover(() => BLUE).scheme(false).deep, undefined);
});

test("a gray cover stays gray", () => {
  const scheme = cover((x) => [.3 + .5 * x, 0, 0]).scheme(false);
  assert.ok(scheme.gray && !scheme.accent);
  const [r, g, b] = at(slantPixels(scheme, false, 80, 50), 60, 25);
  assert.ok(Math.max(r!, g!, b!) - Math.min(r!, g!, b!) < 12);
});

test("the words on the button can be read, whatever its color", () => {
  const read = (css: string) => (css === "white" ? [1, 0, 0] : css.slice(6, -1).split(" ").map(Number)) as [number, number, number];
  const light = (css: string) => { const [r, g, b] = toLinear(read(css)); return .2126 * r + .7152 * g + .0722 * b + .05; };
  const base: CoverColors = { hue: 0, gray: false, dark: false, slant: 1, rim: .7, swatches: [], vivid: [], gold: undefined };
  let seen = 0;
  for (let h = 0; h < 360; h += 3) for (const c of [.11, .15, .2]) for (const night of [false, true]) {
    const accent = coverScheme({ ...base, hue: (h + 180) % 360, vivid: [{ h, l: .6, c, area: .1 }] }, night).accent;
    if (!accent) continue;
    seen++;
    const [a, b] = [light(accent.fill), light(accent.ink)];
    assert.ok(Math.max(a, b) / Math.min(a, b) >= 4.45, `${h} ${c} ${night}`);
  }
  assert.ok(seen > 400);
});

test("the light of wide art fades evenly and runs out", () => {
  const width = 200, rays = Array.from({ length: 64 }, () => ({ color: reachable(.8, .1, 250), strength: 1 }));
  const area = { width, height: 118, x: 110, y: 20, w: 70, h: 78, falloff: [{ sigma: 6, share: .5 }, { sigma: 14, share: .5 }] };
  const data = rayPixels(rays, area);
  // Painting directly into an existing canvas buffer must overwrite even transparent pixels.
  const target = new Uint8ClampedArray(data.length).fill(255);
  assert.equal(rayPixels(rays, area, target), target);
  assert.deepEqual(target, data);
  const alpha = (x: number) => data[(59 * width + x) * 4 + 3]!;
  for (let x = 1; x < 110; x++) assert.ok(alpha(x) >= alpha(x - 1), `${x}`);
  assert.equal(alpha(20), 0);
  assert.ok(alpha(145) > 250);
});

test("the ground turns with an upright screen", () => {
  const scheme = cover(() => BLUE).scheme(false);
  const beside = slantPixels(scheme, false, 80, 50), above = slantPixels(scheme, true, 80, 50);
  assert.ok(at(beside, 78, 25)[0]! < at(beside, 2, 25)[0]! - 40);
  assert.ok(at(above, 40, 1)[0]! < at(above, 40, 48)[0]! - 40);
});

/** How often a run of pixels turns between rising and falling. */
function turns(values: number[]): number {
  let last = 0, count = 0;
  for (let i = 1; i < values.length; i++) {
    const step = Math.sign(values[i]! - values[i - 1]!);
    if (step && last && step !== last) count++;
    if (step) last = step;
  }
  return count;
}

test("the ambient ground runs smoothly, stays light by day and dark by night, and turns upright", () => {
  const duo = cover((_, y) => (y < .5 ? BLUE : [.6, .18, 320]));
  for (const night of [false, true]) {
    const scheme = duo.scheme(night);
    const data = ambientPixels(scheme, false, false, 64, 64);
    assert.ok(data.every((v, i) => i % 4 !== 3 || v === 255));
    for (let line = 0; line < 64; line++) for (let c = 0; c < 3; c++) {
      assert.ok(turns(Array.from({ length: 64 }, (_, i) => data[(line * 64 + i) * 4 + c]!)) <= 8, `row ${line}`);
      assert.ok(turns(Array.from({ length: 64 }, (_, i) => data[(i * 64 + line) * 4 + c]!)) <= 8, `col ${line}`);
    }
    const words = at(ambientPixels(scheme, false, false, 80, 50), 4, 25);
    assert.ok(night ? Math.max(...words) < 90 : Math.min(...words) > 200, `${words}`);
  }
  // By day a dark cover stays pale behind the words and deepens behind the cover, never turning pastel pink.
  const darkDay = ambientPixels(cover((x) => (x < .3 ? RED : [.12, .01, 20])).scheme(false), false, false, 80, 50);
  assert.ok(Math.min(...at(darkDay, 4, 25)) > 220);
  assert.ok(Math.max(...at(darkDay, 72, 25)) < 90);
  // Upright rotates the richer cover side from right to top.
  const scheme = cover(() => BLUE).scheme(false);
  const beside = ambientPixels(scheme, false, false, 80, 50), above = ambientPixels(scheme, true, false, 80, 50);
  assert.ok(at(beside, 74, 25)[0]! < at(beside, 4, 25)[0]! - 25);
  assert.ok(at(above, 40, 4)[0]! < at(above, 40, 46)[0]! - 25);
});

test("a plain border does not dull the cover's glow, and sunlit gold stays bright by day", () => {
  const framed = cover((x, y) => (x < .08 || x > .92 || y < .08 || y > .92 ? [.05, 0, 0] : BLUE));
  const rays = framed.glow(false);
  // Outer ring of the 8x8 glow should still carry blue chroma, not black border gray.
  const edgeChroma = Math.hypot(rays[0]!.color[1], rays[0]!.color[2]);
  assert.ok(edgeChroma > .08, String(edgeChroma));
  // Daytime gold glow stays luminous rather than dipping darker than a pale gold ground.
  const goldRays = cover(() => GOLD).glow(false);
  assert.ok(goldRays[0]!.color[0] > .86, String(goldRays[0]!.color[0]));
});

test("card ray falloff fades smoothly and is gentler than wide art", () => {
  const width = 200, rays = Array.from({ length: 64 }, () => ({ color: reachable(.8, .1, 250), strength: 1 }));
  const card = rayPixels(rays, { width, height: 118, x: 117, y: 20, w: 56, h: 74, falloff: [{ sigma: 8, share: .22 }, { sigma: 18, share: .46 }, { sigma: 32, share: .32 }], gain: 1.25 });
  const calm = rayPixels(rays, { width, height: 118, x: 117, y: 20, w: 56, h: 74, falloff: [{ sigma: 8, share: .22 }, { sigma: 18, share: .46 }, { sigma: 32, share: .32 }], gain: .8 });
  const alpha = (data: Uint8ClampedArray, x: number) => data[(59 * width + x) * 4 + 3]!;
  for (let x = 1; x < 117; x++) assert.ok(alpha(card, x) >= alpha(card, x - 1), `${x}`);
  assert.ok(alpha(card, 110) > alpha(calm, 110));
  assert.ok(alpha(card, 110) < 220);
});

test("white-paper covers stay airy by day without emitting a chalk-white halo, and clashing accents stay quiet", () => {
  // Mostly white paper with a coral umbrella band across the top.
  const paperCover = cover((_, y) => (y < .26 ? [.65, .16, 20] : WHITE));
  const dayScheme = paperCover.scheme(false);
  assert.ok((dayScheme.paper ?? 0) > .3, `paper share ${dayScheme.paper}`);
  const dayRays = paperCover.glow(false);
  // Bottom white-paper cells must emit zero chalk-white fog in daylight.
  assert.ok(dayRays[63]!.strength < .02, `white cell strength ${dayRays[63]!.strength}`);
  // A small opposite-hue orange patch on a blue cover does not emit orange light.
  const blueWithOrange = cover((x, y) => (x > .75 && y > .75 ? [.7, .17, 55] : BLUE));
  const corner = blueWithOrange.glow(false)[63]!;
  assert.ok(corner.strength < .22, `clashing corner strength ${corner.strength}`);
});
