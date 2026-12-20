import test from "node:test";
import assert from "node:assert/strict";
import { cropBox, resizeCrop, coverQuery, batchTargets } from "./cover-crop.ts";

// spec: HOST-VNDB-1
test("bound games use the visual novel ID even after a display name change", () => {
  const game = { title: "Custom title", vndb: { title: "Database name", id: "v17" } };
  assert.equal(coverQuery(game), "v17");
  assert.equal(coverQuery({ title: " Some title " }), "Some title");
});

test("batch lookup leaves custom images alone unless requested", () => {
  const games = [{ customCover: null }, { customCover: "custom.png" }, {}];
  assert.deepEqual(batchTargets(games, false), [games[0], games[2]]);
  assert.deepEqual(batchTargets(games, true), games);
});

test("the preview crop stays inside the original at each corner and aspect ratio", () => {
  for (const source of [5 / 7, 1, 16 / 9]) {
    assert.deepEqual(cropBox(source, source, 1, 0.5, 0.5), { x: 0, y: 0, w: 1, h: 1 });
    for (const target of [0.3, 5 / 7, 1, 16 / 9, 3])
      for (const zoom of [1, 2, 5])
        for (const x of [-1, 0.5, 2])
          for (const y of [-1, 0.5, 2]) {
            const crop = cropBox(source, target, zoom, x, y);
            assert.ok(crop.x >= 0 && crop.x + crop.w <= 1);
            assert.ok(crop.y >= 0 && crop.y + crop.h <= 1);
            assert.ok(Math.abs((source * crop.w) / crop.h - target) < 1e-8);
          }
  }
});
test("dragging a handle pins the opposite corner and respects the zoom limits", () => {
  const start = cropBox(1, 1, 1, 0.5, 0.5);
  for (const corner of ["nw", "ne", "sw", "se"]) {
    const sx = corner.endsWith("e") ? 1 : -1,
      sy = corner.startsWith("s") ? 1 : -1;
    const result = resizeCrop(start, 1, corner, -sx * 0.4, -sy * 0.6, false);
    assert.equal(result.zoom, 2);
    assert.equal(result.ratio, 1);
    assert.equal(result.cx, 0.5 - sx * 0.25);
    assert.equal(result.cy, 0.5 - sy * 0.25);
    assert.equal(resizeCrop(start, 1, corner, -sx, -sy, false).zoom, 5);
    const free = resizeCrop(start, 1, corner, -sx * 0.25, -sy * 0.5, true);
    assert.equal(free.ratio, 1.5);
    assert.equal(free.zoom, 4 / 3);
  }
});

test("each free edge moves independently and a locked edge keeps its opposite midpoint fixed", () => {
  const b = { x: 0.2, y: 0.2, w: 0.6, h: 0.6 };
  for (const edge of ["n", "s", "e", "w"]) {
    const horizontal = edge === "e" || edge === "w";
    const dir = edge === "s" || edge === "e" ? 1 : -1;
    for (const free of [true, false]) {
      const r = resizeCrop(b, 1, edge, dir * 0.1, dir * 0.1, free);
      const next = cropBox(1, r.ratio, r.zoom, r.cx, r.cy);
      const near = (a: number, b: number) => assert.ok(Math.abs(a - b) < 1e-8);
      near(next.w, free && !horizontal ? 0.6 : 0.7);
      near(next.h, free && horizontal ? 0.6 : 0.7);
      near(r.cx, horizontal ? 0.5 + dir * 0.05 : 0.5);
      near(r.cy, horizontal ? 0.5 : 0.5 + dir * 0.05);
    }
  }
});
