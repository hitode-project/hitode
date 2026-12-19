import assert from "node:assert/strict";
import test from "node:test";
import { BACKDROPS, DEFAULT_SKIN, resolveSkin, SKINS, skinAttributes, type Skin } from "./skins.ts";

test("Float is the first style and the default for missing or unknown preferences", () => {
  assert.equal(SKINS[0].id, "float");
  assert.equal(DEFAULT_SKIN, SKINS[0]);
  for (const id of [undefined, null, "", "missing"]) assert.equal(resolveSkin(id), DEFAULT_SKIN);
});

test("saved style ids keep their original layouts", () => {
  assert.equal(resolveSkin("columns").layout, "split");
  assert.equal(resolveSkin("float").layout, "floating");
  for (const id of ["immersive", "collage"]) {
    const skin = resolveSkin(id);
    assert.equal(skin.layout, id);
    assert.equal(skin.menu, "cards");
    assert.equal(skin.panels, "cards");
    assert.equal(skinAttributes(skin, "warm").backdrop, "none");
  }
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
