import assert from "node:assert/strict";
import test from "node:test";
import { coverBox, idealImmersiveRatio, immersiveArtUrl, isCompactLandscape, shelfHeight } from "./cover-light.ts";

const screens = [
  [1920, 1080], [3440, 1440], [5120, 1440], // monitors and televisions
  [1470, 923], [1728, 1084], // MacBooks
  [1024, 768], [1180, 820], [1366, 1024], [1133, 744], // iPads
  [1280, 800], [1200, 800], [960, 600], [860, 560], // Android tablets, small windows
] as const;
const ratios = [.5, 5 / 7, 1, 1.2, 1.34, 1.42, 1.78, 2.4];

test("a cover keeps its shape, and leaves room for the words and the row", () => {
  for (const [w, h] of screens) for (const ratio of ratios) {
    const box = coverBox(w, h, ratio), at = `${w}x${h} ${ratio}`;
    const tablet = isCompactLandscape(w, h);
    const boxRatio = box.width / box.height;
    if (box.melts) {
      assert.ok(boxRatio <= ratio + 1e-6 && ratio / boxRatio <= (tablet ? 1.58 : 1.38) + 1e-6, at);
    } else {
      assert.ok(Math.abs(boxRatio - ratio) < 1e-6, at);
    }
    const minX = w * (tablet ? .25 : .31);
    const minWords = tablet ? Math.min(336, w * .31) : Math.min(399, w * .31);
    assert.ok(box.x >= minX - 1e-6 && box.x + box.width <= w + 1e-6 && box.words >= minWords - 1e-6, at);
    assert.ok(box.y >= 0 && box.y + box.height <= h - shelfHeight(w, h) * .85 + 1e-6, at);
    assert.equal(box.melts, ratio > 1.2);
  }
});

test("16:9 banners reach the cover strip on 4:3 landscape tablets without hanging mid-air", () => {
  for (const [w, h] of [[1024, 768], [1180, 820], [1366, 1024]] as const) {
    const shelf = shelfHeight(w, h);
    const box = coverBox(w, h, 16 / 9);
    assert.ok(box.height >= h - shelf - 1e-6, `${w}x${h} -> height ${box.height} vs floor ${h - shelf}`);
  }
});

test("upright, the cover stands above the words", () => {
  for (const [w, h] of [[820, 1180], [1024, 1366], [744, 1133], [800, 1280], [700, 1000]] as const) for (const ratio of ratios) {
    const box = coverBox(w, h, ratio);
    assert.ok(Math.abs(box.width / box.height - ratio) < 1e-6);
    assert.ok(box.x >= -1e-6 && box.x + box.width <= w + 1e-6);
    assert.ok(box.y + box.height <= h - shelfHeight(w, h) - 400 + 1e-6, `${w}x${h} ${ratio}`);
  }
});

test("the row of covers depends on the window alone", () => {
  assert.equal(shelfHeight(3440, 1440), 0);
  assert.equal(shelfHeight(2000, 1000), 0);
  assert.ok(shelfHeight(1920, 1080) > 0 && shelfHeight(820, 1180) > 0);
});

test("a small picture is not blown up", () => {
  assert.equal(coverBox(1920, 1080, 5 / 7, 256).width, 384);
  assert.equal(coverBox(1920, 1080, 1.5, 400).width, 1000);
  assert.equal(coverBox(1920, 1080, 1.5).y, 0);
});

test("recommended Immersive ratio always melts into the hero stage with minimal crop", () => {
  for (const [w, h] of [[1920, 1080], [2560, 1440], [1440, 900], [1512, 982], [1024, 768], [1366, 1024], [3440, 1440], [820, 1180], [768, 1024]] as const) {
    const ratio = idealImmersiveRatio(w, h);
    assert.ok(ratio > 1.2 && ratio <= 2, `${w}x${h} -> ${ratio}`);
    const box = coverBox(w, h, ratio);
    assert.equal(box.melts, true, `${w}x${h} -> melts`);
    assert.ok(Math.abs(box.width / box.height - ratio) < (isCompactLandscape(w, h) ? 0.1 : 0.03), `${w}x${h} -> ${ratio} vs ${box.width / box.height}`);
  }
});

test("card-mode fallback restores original portrait cover while stage mode prefers immersive art", () => {
  const dual = { coverUrl: "box-portrait.jpg", immersiveUrl: "wide-banner.jpg" };
  assert.equal(immersiveArtUrl(dual, true), "wide-banner.jpg");
  assert.equal(immersiveArtUrl(dual, false), "box-portrait.jpg");
  assert.equal(immersiveArtUrl({ coverUrl: "only-cover.jpg" }, true), "only-cover.jpg");
  assert.equal(immersiveArtUrl({ immersiveUrl: "only-wide.jpg" }, false), "only-wide.jpg");
});
