import assert from "node:assert/strict";
import test from "node:test";
import { beamPalette } from "./beam-palette.ts";
import { cleanShade, coverScheme, type CoverColors } from "./cover-scheme.ts";
import { encode, reachable, shown, toLinear, turnTo } from "./oklab.ts";
import { rayPixels, slantPixels } from "./scene-field.ts";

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
  const data = rayPixels(rays, { width, height: 118, x: 110, y: 20, w: 70, h: 78, falloff: [{ sigma: 6, share: .5 }, { sigma: 14, share: .5 }] });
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
