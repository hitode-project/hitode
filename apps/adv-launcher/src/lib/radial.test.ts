import assert from "node:assert/strict";
import test from "node:test";
import { angleOf, PAD_DEAD_ZONE, pickSlot, radialDiameter, TOUCH_DEAD_ZONE, wedgeAt, wedgePath } from "./radial.ts";

const all = Array<boolean>(8).fill(true);

test("angles run clockwise from up", () => {
  assert.equal(angleOf(0, -1), 0);
  assert.equal(angleOf(1, 0), 90);
  assert.equal(angleOf(0, 1), 180);
  assert.equal(angleOf(-1, 0), 270);
});

test("an aim inside the dead zone picks nothing", () => {
  assert.equal(pickSlot(0, -19, all, TOUCH_DEAD_ZONE, null), null);
  assert.equal(pickSlot(0, -20, all, TOUCH_DEAD_ZONE, null), 0);
  assert.equal(pickSlot(0.3, 0.3, all, PAD_DEAD_ZONE, 1), null);
  assert.equal(pickSlot(Number.NaN, 0, all, PAD_DEAD_ZONE, null), null);
});

test("an aim picks the nearest filled slot", () => {
  assert.equal(pickSlot(40, -40, all, TOUCH_DEAD_ZONE, null), 1);
  assert.equal(pickSlot(-40, 0, all, TOUCH_DEAD_ZONE, null), 6);
  // With only ↑ and ↓ filled, a push to the right of up still means up.
  const two = [true, false, false, false, true, false, false, false];
  assert.equal(pickSlot(40, -10, two, TOUCH_DEAD_ZONE, null), 0);
  assert.equal(pickSlot(40, 10, two, TOUCH_DEAD_ZONE, null), 4);
  assert.equal(pickSlot(40, 0, Array<boolean>(8).fill(false), TOUCH_DEAD_ZONE, null), null);
});

test("a pick holds until the aim is well past the boundary", () => {
  const at = (degrees: number) => {
    const r = (degrees * Math.PI) / 180;
    return [Math.sin(r) * 100, -Math.cos(r) * 100] as const;
  };
  // The ↑/↗ boundary is at 22.5°.
  assert.equal(pickSlot(...at(25), all, TOUCH_DEAD_ZONE, 0), 0);
  assert.equal(pickSlot(...at(32), all, TOUCH_DEAD_ZONE, 0), 0);
  assert.equal(pickSlot(...at(33), all, TOUCH_DEAD_ZONE, 0), 1);
  assert.equal(pickSlot(...at(25), all, TOUCH_DEAD_ZONE, null), 1);
  // A previous pick that was emptied does not hold.
  const noUp = [false, ...Array<boolean>(7).fill(true)];
  assert.equal(pickSlot(...at(5), noUp, TOUCH_DEAD_ZONE, 0), 1);
});

test("the radial is sized for thumbs on phones and for distance on big screens", () => {
  assert.equal(radialDiameter(390, 390), 216);
  // A short landscape phone caps it at 60% of the height, never under 188.
  assert.equal(radialDiameter(320, 340), 204);
  assert.equal(radialDiameter(300, 300), 188);
  assert.equal(Math.round(radialDiameter(1440, 1440)), 475);
});

test("a tap picks the filled wedge under it, not the hub or far outside", () => {
  const filled = [true, false, true, false, true, false, true, false];
  assert.equal(wedgeAt(0, -80, 100, filled), 0);
  assert.equal(wedgeAt(75, 5, 100, filled), 2);
  // Inside the hub, or past the rim and its slack, picks nothing.
  assert.equal(wedgeAt(0, -20, 100, filled), null);
  assert.equal(wedgeAt(0, -120, 100, filled), null);
  // An empty wedge yields to its nearest filled neighbour.
  assert.equal(wedgeAt(56, -56, 100, filled), 0);
});

test("a wedge path starts on the rim and closes", () => {
  const path = wedgePath(0, 100, 36);
  assert.match(path, /^M-?\d+\.\d+ -\d+\.\d+ A100 100 0 0 1 .* A36 36 0 0 0 .* Z$/);
});
