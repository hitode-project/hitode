import assert from "node:assert/strict";
import test from "node:test";
import { coverPalette, dominantHue, paletteField, paletteFieldSurface, coverHue, releaseCoverHueMemory } from "./cover-hue.ts";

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
    assert.equal(imagePalette(copy, url)?.hue, 260);
    const owner = {};
    assert.equal(coverHue(copy, owner), 260);
    assert.equal(coverHue({ src: copy.src } as HTMLImageElement, owner), 260);
    assert.equal(coverHue({ src: copy.src + "2" } as HTMLImageElement, owner), undefined);
    assert.equal(imagePalette(native)?.hue, 260);
    assert.equal(imagePalette({ src: "cover://localhost/other.jpg" } as HTMLImageElement), undefined);
  } finally {
    Reflect.deleteProperty(globalThis, "document");
  }
});

test("the scalable immersive field keeps all eight ellipses in CSS stacking order", () => {
  const colors = Array.from({ length: 9 }, (_, i) => `oklch(0.8 0.1 ${i * 10})`);
  const image = decodeURIComponent(paletteField(colors).split('"')[1]!);
  assert.ok(image.includes('preserveAspectRatio="none"'));
  assert.ok(image.includes(`height="100" fill="${colors[4]}"`));
  const ellipses = [...image.matchAll(/<radialGradient id="g(\d)">/g)];
  assert.deepEqual(ellipses.map(m => Number(m[1])), [7, 1, 3, 5, 6, 8, 2, 0]);
  assert.equal(image.match(/width="104" height="140"/g)?.length, 8);
  assert.equal(image.match(/stop-opacity="0"/g)?.length, 8);
});

test("paletteFieldSurface falls back to SVG without DOM and caches rendered PNG surfaces", () => {
  const colors = Array.from({ length: 9 }, (_, i) => `oklch(0.8 0.1 ${i * 10})`);
  assert.equal(paletteFieldSurface(colors), paletteField(colors));

  let renders = 0;
  let fillStyle = "";
  const context = {
    get fillStyle() { return fillStyle; },
    set fillStyle(value: string) { fillStyle = value; },
    fillRect() {},
    save() {},
    restore() {},
    translate() {},
    scale() {},
    createRadialGradient() {
      return { addColorStop() {} };
    },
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
    const first = paletteFieldSurface(colors);
    const second = paletteFieldSurface(colors);
    assert.equal(first, 'url("data:image/png;base64,fake1") 0 0 / 100% 100% no-repeat');
    assert.equal(second, first);
    assert.equal(renders, 1);
    assert.equal(canvas.width, 64);
    assert.equal(canvas.height, 64);
    releaseCoverHueMemory();
    assert.equal(canvas.width, 0);
    assert.equal(canvas.height, 0);
    const third = paletteFieldSurface(colors);
    assert.equal(third, 'url("data:image/png;base64,fake2") 0 0 / 100% 100% no-repeat');
    assert.equal(renders, 2);
  } finally {
    releaseCoverHueMemory();
    Reflect.deleteProperty(globalThis, "document");
  }
});
