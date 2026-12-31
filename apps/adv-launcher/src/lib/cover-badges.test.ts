import assert from "node:assert/strict";
import test from "node:test";
import { DEFAULT_BADGES, knownBadges, placeBadge } from "./cover-badges.ts";

test("saved corners keep valid choices and fall back one by one", () => {
  assert.deepEqual(knownBadges(undefined), DEFAULT_BADGES);
  assert.deepEqual(knownBadges(null), DEFAULT_BADGES);
  assert.deepEqual(knownBadges({ topLeft: "favorite", topRight: "engine", extra: "source" }), {
    ...DEFAULT_BADGES, topLeft: "favorite",
  });
  assert.equal(knownBadges({ topRight: "source" }).topRight, "source");
});

test("a badge moves to the corner it is picked for and trades places", () => {
  const badges = { topLeft: "favorite", topRight: "source", bottomLeft: "none", bottomRight: "none" } as const;
  assert.deepEqual(placeBadge(badges, "bottomLeft", "source"), { ...badges, topRight: "none", bottomLeft: "source" });
  assert.deepEqual(placeBadge(badges, "topLeft", "source"), { ...badges, topLeft: "source", topRight: "favorite" });
  assert.deepEqual(placeBadge(badges, "topRight", "source"), badges);
  assert.deepEqual(placeBadge(badges, "topRight", "none"), { ...badges, topRight: "none" });
});
