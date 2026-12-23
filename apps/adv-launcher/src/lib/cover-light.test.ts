import assert from "node:assert/strict";
import test from "node:test";
import { coverBox } from "./cover-light.ts";

test("a cover keeps its shape and stays on the stage", () => {
  for (const [w, h] of [[1280, 720], [2560, 1080], [1024, 768], [3840, 2160]] as const) {
    for (const ratio of [.5, 5 / 7, 1, 1.2, 1.41, 1.78, 2.4]) {
      const box = coverBox(w, h, ratio);
      assert.ok(Math.abs(box.width / box.height - ratio) < 1e-6);
      assert.ok(box.y >= -1e-6 && box.y + box.height <= h + 1e-6, `${w}x${h} ${ratio}`);
      assert.ok(box.x >= w * .35 && box.x + box.width <= w + 1e-6, `${w}x${h} ${ratio}: room for the words`);
      assert.equal(box.melts, ratio > 1.2);
    }
  }
});

test("a small picture is not blown up", () => {
  const box = coverBox(1920, 1080, 5 / 7, 256);
  assert.equal(box.width, 384);
  assert.ok(Math.abs(box.y * 2 + box.height - 1080) < 1e-6);
  assert.equal(coverBox(1920, 1080, 1.5).y, 0);
});
