import assert from "node:assert/strict";
import test from "node:test";
import { coverPalette, nightColor, dominantHue, groundGradient, groundSurface, coverHue, releaseCoverHueMemory } from "./cover-hue.ts";
import type { Ground } from "./smooth-field.ts";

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
  assert.ok(coverPalette(pixels).gray);
  for (let y = 0; y < 24; y++) {
    for (let x = 0; x < 8; x++) pixels.set([255, 45, 20, 255], (24 * y + x) * 4);
  }
  const palette = coverPalette(pixels);
  assert.equal(palette.gray, false);
  assert.equal(palette.fromLeft, true);
  pixels.fill(255);
  assert.ok(coverPalette(pixels).gray);
});

test("the theme decides how light the ground is, for every cover", () => {
  const tones = (ground: Ground) => [ground.from, ground.to, ...ground.spots.map((spot) => spot.color)].map(([l]) => l);
  const cover = (rgb: number[]) => {
    const pixels = new Uint8ClampedArray(24 * 24 * 4);
    for (let i = 0; i < pixels.length; i += 4) pixels.set([...rgb, 255], i);
    return coverPalette(pixels);
  };
  const somber = cover([40, 10, 60]), bright = cover([255, 210, 225]);
  for (const palette of [somber, bright, cover([0, 0, 0]), cover([255, 255, 255])]) {
    for (const l of tones(palette.ground(false))) assert.ok(l >= .78, String(l));
    for (const l of tones(palette.ground(true))) assert.ok(l <= .49, String(l));
  }
  // Within a theme a deep color still gives the deeper ground.
  for (const night of [false, true]) assert.ok(somber.ground(night).to[0] < bright.ground(night).to[0]);
});

test("no cover turns the night brown or olive", () => {
  for (let hue = 0; hue < 360; hue++) {
    const turned = Number(nightColor(.3, .1, hue).match(/ (\d+)\)$/)![1]);
    assert.ok(turned === 0 || turned >= 135, `${hue} became ${turned}`);
  }
  assert.equal(nightColor(.3, .1, 256), "oklch(0.300 0.100 256)");
});

test("a local copy can supply the palette for an unreadable protocol cover", async () => {
  const { imagePalette } = await import("./cover-hue.ts");
  const url = "cover://localhost/test.jpg";
  const native = { src: url } as HTMLImageElement;
  const copy = { src: "data:image/jpeg;base64,example" } as HTMLImageElement;
  let source: HTMLImageElement;
  const pixels = new Uint8ClampedArray(24 * 24 * 4);
  for (let i = 0; i < pixels.length; i += 4) pixels.set([0, 0, 255, 255], i);
  const context = {
    clearRect() {},
    drawImage(image: HTMLImageElement) { source = image; },
    getImageData() {
      if (source !== copy) throw new Error("Canvas is tainted");
      return { data: pixels };
    },
  };
  const canvas = { getContext: () => context };
  Object.defineProperty(globalThis, "document", {
    configurable: true, value: { createElement: () => canvas },
  });
  try {
    assert.equal(imagePalette(native), undefined);
    assert.equal(imagePalette(copy, url)?.hue, 264);
    const owner = {};
    assert.equal(coverHue(copy, owner), 260);
    assert.equal(coverHue({ src: copy.src } as HTMLImageElement, owner), 260);
    assert.equal(coverHue({ src: copy.src + "2" } as HTMLImageElement, owner), undefined);
    assert.equal(imagePalette(native)?.hue, 264);
    assert.equal(imagePalette({ src: "cover://localhost/other.jpg" } as HTMLImageElement), undefined);
  } finally {
    Reflect.deleteProperty(globalThis, "document");
  }
});

/** A cover of vertical bands. */
function bands(...colors: number[][]): Uint8ClampedArray {
  const pixels = new Uint8ClampedArray(24 * 24 * 4);
  for (let i = 0; i < 24 * 24; i++) pixels.set([...colors[Math.floor((i % 24) * colors.length / 24)]!, 255], i * 4);
  return pixels;
}
const hueOf = ([, a, b]: readonly [number, number, number]) => (Math.atan2(b, a) * 180 / Math.PI + 360) % 360;

test("the main color carries the ground and another color of the cover joins it", () => {
  const blue = [20, 90, 230], red = [230, 40, 60];
  const palette = coverPalette(bands(blue, blue, blue, red));
  const { from, to, spots } = palette.ground(false);
  for (const tone of [from, to]) assert.ok(Math.abs(hueOf(tone) - palette.hue) < 20);
  const spot = hueOf(spots[0]!.color);
  assert.ok(spot < 40 || spot > 340, String(spot));
  // A cover of a single color drifts to its neighbors only.
  const plain = coverPalette(bands(blue));
  for (const { color } of plain.ground(false).spots) assert.ok(Math.abs(hueOf(color) - plain.hue) < 40);
});

test("colors of one hue keep their own depth and vividness", () => {
  const vivid = (ground: Ground) => Math.hypot(ground.to[1], ground.to[2]);
  const sky = coverPalette(bands([60, 180, 250])), slate = coverPalette(bands([70, 95, 135]));
  for (const night of [false, true]) {
    assert.ok(sky.ground(night).to[0] > slate.ground(night).to[0] + .01);
  }
  const bright = coverPalette(bands([235, 90, 170])), dusty = coverPalette(bands([190, 145, 170]));
  for (const night of [false, true]) assert.ok(vivid(bright.ground(night)) > vivid(dusty.ground(night)) + .01);
  // Neither the hue nor the controls of a gray cover pretend to a color.
  assert.ok(coverPalette(bands([40, 40, 42], [240, 240, 240])).tint < .2);
});

test("the scene at the edges outweighs as much of another color in the middle", () => {
  assert.ok(Math.abs(coverPalette(bands([20, 90, 230], [230, 40, 60], [230, 40, 60], [20, 90, 230])).hue - 262) < 8);
});

test("hair and skin do not count as another color", () => {
  const { spots } = coverPalette(bands([20, 90, 230], [150, 125, 115])).ground(false);
  for (const { color } of spots) assert.ok(hueOf(color) > 200, String(hueOf(color)));
});

test("no edge of the day is yellow green", () => {
  for (const main of [[240, 150, 60], [230, 40, 60], [20, 90, 230]]) for (const other of [[150, 200, 50], [40, 190, 210], main]) {
    for (const { color } of coverPalette(bands(main, main, other)).ground(false).spots) {
      const hue = hueOf(color);
      assert.ok(hue < 91 || hue > 144, `${main} with ${other}: ${hue}`);
    }
  }
});

test("no color at the edge of the night is olive or brown", () => {
  for (const main of [[230, 40, 60], [20, 90, 230], [150, 40, 200]]) for (const other of [[120, 190, 40], [230, 200, 40], [235, 130, 30]]) {
    for (const { color } of coverPalette(bands(main, main, other)).ground(true).spots) {
      const hue = hueOf(color);
      assert.ok(hue < 45 || hue > 150, `${main} with ${other}: ${hue}`);
    }
  }
});

test("the ground falls back to CSS without a canvas and keeps what it painted", () => {
  const ground = coverPalette(bands([20, 90, 230], [230, 40, 60])).ground(false);
  assert.equal(groundSurface(ground), groundGradient(ground));
  assert.equal(groundGradient(ground).match(/radial-gradient/g)?.length, 2);

  let renders = 0;
  const context = {
    createImageData: (w: number, h: number) => ({ data: new Uint8ClampedArray(w * h * 4) }),
    putImageData() {},
  };
  const canvas = {
    width: 0,
    height: 0,
    getContext: () => context,
    toDataURL: () => {
      renders++;
      return `data:image/png;base64,fake${renders}`;
    },
  };
  Object.defineProperty(globalThis, "document", {
    configurable: true, value: { createElement: () => canvas },
  });
  try {
    const first = groundSurface(ground);
    const second = groundSurface(ground);
    assert.equal(first, 'url("data:image/png;base64,fake1") 0 0 / 100% 100% no-repeat');
    assert.equal(second, first);
    assert.equal(renders, 1);
    assert.equal(canvas.width, 80);
    assert.equal(canvas.height, 50);
    releaseCoverHueMemory();
    assert.equal(canvas.width, 0);
    assert.equal(canvas.height, 0);
    const third = groundSurface(ground);
    assert.equal(third, 'url("data:image/png;base64,fake2") 0 0 / 100% 100% no-repeat');
    assert.equal(renders, 2);
  } finally {
    releaseCoverHueMemory();
    Reflect.deleteProperty(globalThis, "document");
  }
});
