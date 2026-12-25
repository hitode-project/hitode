import assert from "node:assert/strict";
import test from "node:test";
import { ambientSurface, coverHue, coverPalette, dominantHue, releaseCoverHueMemory, slantSurface, solidSurface } from "./cover-hue.ts";

test("neutral and transparent cover pixels leave the accent as fallback", () => {
  assert.equal(dominantHue(new Uint8ClampedArray([255, 255, 255, 255, 255, 0, 0, 0])), undefined);
});

test("a dominant color wins over small accents and neutral backgrounds", () => {
  const pixels = new Uint8ClampedArray([0, 0, 255, 255, 0, 0, 255, 255, 255, 0, 0, 255, 90, 90, 90, 255]);
  assert.equal(dominantHue(pixels), 260);
});

test("close-up skin and brown hair do not override clothing and scene hues", () => {
  const side = 24;
  const pixels = new Uint8ClampedArray(side * side * 4);
  for (let y = 0; y < side; y++) {
    for (let x = 0; x < side; x++) {
      // Center 65% warm peach skin + brown hair, smaller sailor-blue scarf band below.
      const isScarf = y >= 15 && y <= 20 && x >= 6 && x <= 17;
      const isHair = y < 8 && x >= 4 && x <= 19;
      const rgb = isScarf ? [58, 122, 178] : isHair ? [96, 66, 56] : [244, 204, 178];
      pixels.set([...rgb, 255], (y * side + x) * 4);
    }
  }
  const hue = dominantHue(pixels)!;
  assert.ok(hue >= 220 && hue <= 265, `expected sailor blue, got ${hue}`);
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

test("complementary blue and orange pixels are not misclassified as gray", () => {
  const pixels = new Uint8ClampedArray(48 * 48 * 4);
  for (let y = 0; y < 48; y++) {
    for (let x = 0; x < 48; x++) {
      const rgb = (x + y) % 2 === 0 ? [30, 110, 240] : [245, 145, 35];
      pixels.set([...rgb, 255], (y * 48 + x) * 4);
    }
  }
  const palette = coverPalette(pixels);
  assert.equal(palette.gray, false);
  assert.ok(palette.tint > .8);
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
    releaseCoverHueMemory();
    Reflect.deleteProperty(globalThis, "document");
  }
});

/** A cover of vertical bands. */
function bands(...colors: number[][]): Uint8ClampedArray {
  const pixels = new Uint8ClampedArray(48 * 48 * 4);
  for (let i = 0; i < 48 * 48; i++) pixels.set([...colors[Math.floor((i % 48) * colors.length / 48)]!, 255], i * 4);
  return pixels;
}

test("solid surfaces keep day light, night dark, and switch direction upright", () => {
  const palette = coverPalette(bands([20, 90, 230]));
  const day = solidSurface(palette.scheme(false), false);
  const night = solidSurface(palette.scheme(true), true);
  assert.ok(day.startsWith("linear-gradient(135deg, oklab("), day);
  assert.ok(night.startsWith("linear-gradient(to top, oklab("), night);
  const lightnesses = (css: string) => Array.from(css.matchAll(/oklab\(([0-9.]+)/g), (m) => Number(m[1]));
  for (const l of lightnesses(day)) assert.ok(l >= .79 && l <= .95, String(l));
  for (const l of lightnesses(night)) assert.ok(l >= .19 && l <= .36, String(l));
});

test("ambient and slant surfaces fall back to CSS without a canvas and cache what they paint", () => {
  const scheme = coverPalette(bands([20, 90, 230], [230, 40, 60])).scheme(false);
  assert.equal(ambientSurface(scheme, false), solidSurface(scheme, false));
  assert.ok(slantSurface(scheme, false).startsWith("linear-gradient(to right,"));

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
    const first = ambientSurface(scheme, false);
    const second = ambientSurface(scheme, false);
    const calm = ambientSurface(scheme, false, true);
    assert.equal(first, 'url("data:image/png;base64,fake1") 0 0 / 100% 100% no-repeat');
    assert.equal(second, first);
    assert.equal(calm, 'url("data:image/png;base64,fake2") 0 0 / 100% 100% no-repeat');
    assert.equal(renders, 2);
    assert.equal(canvas.width, 80);
    assert.equal(canvas.height, 50);
    releaseCoverHueMemory();
    assert.equal(canvas.width, 0);
    assert.equal(canvas.height, 0);
    const third = ambientSurface(scheme, false);
    assert.equal(third, 'url("data:image/png;base64,fake3") 0 0 / 100% 100% no-repeat');
    assert.equal(renders, 3);
  } finally {
    releaseCoverHueMemory();
    Reflect.deleteProperty(globalThis, "document");
  }
});
