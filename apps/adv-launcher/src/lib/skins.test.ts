import assert from "node:assert/strict";
import test from "node:test";
import { BACKDROPS, resolveSkin, SKINS, skinAttributes, type Skin } from "./skins.ts";

test("saved style ids remain stable and unknown styles fall back to Columns", () => {
  assert.equal(resolveSkin("columns").layout, "split");
  assert.equal(resolveSkin("float").layout, "floating");
  for (const id of [undefined, null, "", "missing"]) assert.equal(resolveSkin(id).id, "columns");
});

test("every registered skin has a unique id and consistent grid spacing", () => {
  const ids = new Set<string>();
  for (const skin of SKINS) {
    assert.match(skin.id, /^[a-z][a-z0-9-]*$/);
    assert.ok(!ids.has(skin.id));
    ids.add(skin.id);
    assert.equal(resolveSkin(skin.id), skin);
    for (const gap of [skin.gridGap, skin.phoneGap]) assert.ok(Number.isFinite(gap) && gap >= 0);
  }
});

test("changing style hides unsupported backdrops without changing the selected backdrop", () => {
  for (const [value] of BACKDROPS) {
    assert.equal(skinAttributes(resolveSkin("float"), value).backdrop, value);
    assert.equal(skinAttributes(resolveSkin("columns"), value).backdrop, "none");
  }
});

test("a new skin can combine a split library, card panels and a list menu", () => {
  const skin: Skin = { ...resolveSkin("columns"), id: "mixed", panels: "cards", backdrops: true };
  assert.deepEqual(skinAttributes(skin, "warm"), {
    skin: "mixed", layout: "split", panels: "cards", menu: "list", material: "raised", backdrop: "warm",
  });
});
