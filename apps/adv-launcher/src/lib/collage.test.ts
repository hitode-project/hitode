import assert from "node:assert/strict";
import test from "node:test";
import { illustrations } from "./collage-art.js";
import { stickers } from "./collage.ts";

const items = Array.from({ length: 80 }, (_, index) => ({
  id: String(index),
  ratio: [5 / 7, 1.65, 1, 0.45, 2.2][index % 5]!,
}));

test("mixed stickers fit the board and keep their tilt across zoom and reorder", () => {
  for (const width of [276, 360, 816, 1460]) {
    const layout = (games: typeof items, zoom: number) =>
      stickers(games, width, width < 700, false, true, true, zoom);
    const small = layout(items, 0.65);
    const large = layout(items, 1.55);
    assert.ok(large.height > small.height);
    assert.deepEqual(
      small.positions.map((p) => p.tilt),
      layout(items.slice().reverse(), 1)
        .positions.map((p) => p.tilt)
        .reverse(),
    );
    for (const { positions, height, border } of [small, large]) {
      assert.equal(positions.length, items.length);
      for (const [i, p] of positions.entries()) {
        assert.ok(p.x >= 0 && p.x + p.w + 2 * border <= width + 0.001);
        assert.ok(p.y >= 0 && p.y + p.h + 2 * border <= height);
        assert.ok(Math.abs(p.w / p.h - items[i]!.ratio) < 0.001);
        assert.ok(p.tilt !== 0);
        assert.equal(p.tilt, small.positions[i]!.tilt);
      }
    }
  }
});

test("aligned stickers share the bottom edge of each row and keep their aspect ratios", () => {
  const { positions } = stickers(items, 1024, false, true, false, true);
  for (const [i, p] of positions.entries()) {
    assert.equal(p.tilt, 0);
    assert.ok(Math.abs(p.w / p.h - items[i]!.ratio) < 0.001);
    const prev = positions[i - 1];
    if (prev?.row === p.row) {
      assert.ok(prev.x + prev.w < p.x);
      assert.ok(Math.abs(prev.y + prev.h - p.y - p.h) < 0.001);
    }
  }
});

test("each accent has a distinct scalable day and night illustration at both widths", () => {
  for (const phone of [true, false]) {
    const art = illustrations(phone);
    const scenes = new Set<string>();
    for (const accent of ["blue", "sky", "teal", "green", "amber", "pink", "violet", "graphite"] as const) {
      for (const dark of [false, true]) {
        const thumbnail = decodeURIComponent(art.preview(accent, dark));
        assert.ok(thumbnail.includes("viewBox="));
        assert.doesNotMatch(thumbnail, /NaN|undefined|Infinity|href="https?:/);
        const motif = decodeURIComponent(art.motif(accent, dark));
        assert.ok(motif.includes("viewBox="));
        assert.doesNotMatch(motif, /NaN|undefined|Infinity|href="https?:/);
        const scene = decodeURIComponent(art.background(accent, dark, 950));
        assert.ok(scene.includes('viewBox="0 0 ' + (phone ? 390 : 1280) + ' 950"'));
        assert.doesNotMatch(scene, /NaN|undefined|Infinity|href="https?:/);
        scenes.add(scene);
      }
    }
    assert.equal(scenes.size, 16);
  }
});
