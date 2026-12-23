import assert from "node:assert/strict";
import test from "node:test";
import { glowPixels, groundPixels, type Rgb } from "./smooth-field.ts";

const colors: Rgb[] = [[200, 190, 250], [190, 200, 250], [150, 210, 255], [225, 185, 215], [215, 180, 220], [230, 170, 210], [250, 170, 160], [245, 170, 175], [235, 165, 195]];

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

test("the ground runs smoothly from color to color", () => {
  const size = 64;
  const data = groundPixels({
    from: [.93, .01, -.05], to: [.83, -.02, -.1],
    spots: [{ color: [.87, .1, .04], strength: .8 }, { color: [.87, -.08, .07], strength: .6 }],
  }, size, size);
  for (let line = 0; line < size; line++) for (let c = 0; c < 4; c++) {
    // The colors themselves make a few turns; ripples make dozens.
    assert.ok(turns(Array.from({ length: size }, (_, i) => data[(line * size + i) * 4 + c]!)) <= 8, `row ${line}`);
    assert.ok(turns(Array.from({ length: size }, (_, i) => data[(i * size + line) * 4 + c]!)) <= 8, `column ${line}`);
  }
  assert.ok(data.every((v, i) => i % 4 !== 3 || v === 255));
});

test("the light fades evenly and runs out", () => {
  const width = 200, height = 118;
  const data = glowPixels(colors, { width, height, x: 110, y: 20, w: 70, h: 78, sigma: 10.5 });
  const at = (x: number, y: number, c: number) => data[(y * width + x) * 4 + c]!;
  for (let y = 0; y < height; y++) for (let x = 1; x < 110; x++) assert.ok(at(x, y, 3) >= at(x - 1, y, 3), `${x},${y}`);
  assert.equal(at(20, 59, 3), 0);
  assert.ok(at(145, 59, 3) > 250);
  // Even faint light keeps the colors of its side of the cover.
  for (let x = 85; x < 110; x++) assert.ok(at(x, 59, 0) >= 200 && at(x, 59, 2) >= 200);
});
