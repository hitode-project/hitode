import assert from "node:assert/strict";
import test from "node:test";
import { findSpatialTarget, rangeStep, scrollDelta, type Box, type Candidate } from "./spatial-nav.ts";

function box(x: number, y: number, w: number, h: number): Box {
  return { left: x, top: y, right: x + w, bottom: y + h };
}

test("findSpatialTarget stays in column on a grid and crosses into adjacent panels", () => {
  // 3x2 grid on the left, detail button on the right.
  const grid: Candidate<string>[] = [
    { item: "g0", rect: box(0, 0, 100, 100) },
    { item: "g1", rect: box(120, 0, 100, 100) },
    { item: "g2", rect: box(240, 0, 100, 100) },
    { item: "g3", rect: box(0, 120, 100, 100) },
    { item: "g4", rect: box(120, 120, 100, 100) },
    { item: "g5", rect: box(240, 120, 100, 100) },
    { item: "play", rect: box(380, 110, 180, 40) },
  ];

  // Moving down from g2 picks g5 directly below, not the slightly higher detail button to its right.
  assert.equal(findSpatialTarget(grid[2]!.rect, grid, "down"), "g5");
  // Moving right from g2 crosses cleanly into the detail panel.
  assert.equal(findSpatialTarget(grid[2]!.rect, grid, "right"), "play");
  // Moving left from the detail panel returns to the nearest card.
  assert.equal(findSpatialTarget(grid[6]!.rect, grid, "left"), "g5");
  // Moving up from the top row returns null.
  assert.equal(findSpatialTarget(grid[1]!.rect, grid, "up"), null);
});

test("findSpatialTarget reaches an off-axis target on a partial last row", () => {
  const grid: Candidate<string>[] = [
    { item: "g0", rect: box(0, 0, 100, 100) },
    { item: "g1", rect: box(120, 0, 100, 100) },
    { item: "g2", rect: box(240, 0, 100, 100) },
    { item: "g3", rect: box(0, 120, 100, 100) },
  ];
  assert.equal(findSpatialTarget(grid[2]!.rect, grid, "down"), "g3");
});

test("rangeStep uses 5-unit jumps for 0-100 sliders and exact steps for fine ranges", () => {
  assert.equal(rangeStep(0, 100, 1, 50, 1), 55);
  assert.equal(rangeStep(0, 100, 1, 2, -1), 0);
  assert.equal(rangeStep(0.5, 2.0, 0.1, 1.0, 1), 1.1);
  assert.equal(rangeStep(0.5, 2.0, 0.1, 2.0, 1), 2.0);
});

test("scrollDelta scales quadratically and stays zero at rest", () => {
  assert.deepEqual(scrollDelta(0, 0, 0.016), { dx: 0, dy: 0 });
  const half = scrollDelta(0, 0.5, 0.1, 1000);
  const full = scrollDelta(0, 1.0, 0.1, 1000);
  assert.equal(half.dx, 0);
  assert.ok(Math.abs(half.dy - 25) < 0.01);
  assert.ok(Math.abs(full.dy - 100) < 0.01);
});
