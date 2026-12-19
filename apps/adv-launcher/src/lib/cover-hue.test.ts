import assert from "node:assert/strict";
import test from "node:test";
import { coverPalette, dominantHue } from "./cover-hue.ts";

test("neutral and transparent cover pixels leave the accent as fallback", () => {
  assert.equal(dominantHue(new Uint8ClampedArray([255, 255, 255, 255, 255, 0, 0, 0])), undefined);
});

test("a dominant color wins over small accents and neutral backgrounds", () => {
  const pixels = new Uint8ClampedArray([0, 0, 255, 255, 0, 0, 255, 255, 255, 0, 0, 255, 90, 90, 90, 255]);
  assert.equal(dominantHue(pixels), 260);
});

test("immersive colors follow the cover's light side and distinguish gray from color", () => {
  const pixels = new Uint8ClampedArray(24 * 24 * 4);
  for (let i = 0; i < pixels.length; i += 4) pixels[i + 3] = 255;
  const black = coverPalette(pixels);
  assert.ok(black.dark && black.gray);
  for (let y = 0; y < 24; y++) {
    for (let x = 0; x < 8; x++) pixels.set([255, 45, 20, 255], (24 * y + x) * 4);
  }
  const palette = coverPalette(pixels);
  assert.equal(palette.colors.length, 9);
  assert.equal(palette.gray, false);
  assert.equal(palette.fromLeft, true);
  assert.equal(palette.colors[0], palette.colors[6]);
  assert.notEqual(palette.colors[0], palette.colors[2]);
  pixels.fill(255);
  assert.equal(coverPalette(pixels).dark, false);
});
