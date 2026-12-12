import assert from "node:assert/strict";
import test from "node:test";
import { SLOT_FAMILIES, fontFileList, fontReplacements, missingFonts } from "./font-setup.ts";

const auto = { gothic: "auto", mincho: "auto", chinese: "auto" };

test("fontFileList reads setups saved as bare paths and drops malformed entries", () => {
  assert.deepEqual(fontFileList(["/a.ttf", { path: "/b.ttc", families: ["B", 3], aliases: ["ビー"] }, { families: [] }, 7]), [
    { path: "/a.ttf", families: [] },
    { path: "/b.ttc", families: ["B"], aliases: ["ビー"] },
  ]);
  assert.deepEqual(fontFileList(undefined), []);
});

test("a slot choice replaces every family of the slot", () => {
  const replacements = fontReplacements({ ...auto, gothic: "font:Noto Sans JP" }, []);
  assert.deepEqual(Object.keys(replacements), [...SLOT_FAMILIES.gothic]);
  assert.ok(Object.values(replacements).every((target) => target === "Noto Sans JP"));
  assert.deepEqual(fontReplacements(auto, []), {});
});

test("a slot leaves alone the families the chosen file holds itself", () => {
  const collection = {
    path: "/msgothic.ttc",
    families: ["MS Gothic", "ms pgothic", "MS UI Gothic"],
    aliases: ["ＭＳ Ｐゴシック"],
  };
  const other = { path: "/other.ttf", families: ["ＭＳ ゴシック"] };
  const replacements = fontReplacements({ ...auto, gothic: "font:MS Gothic" }, [collection, other]);
  assert.deepEqual(replacements, { "ＭＳ ゴシック": "MS Gothic" });
});

test("the player's own replacements win over a slot's, ignoring case", () => {
  const replacements = fontReplacements({ ...auto, gothic: "font:A" }, [], { "ms gothic": "B", Custom: "C" });
  assert.equal(replacements["MS Gothic"], undefined);
  assert.equal(replacements["ms gothic"], "B");
  assert.equal(replacements.Custom, "C");
  assert.equal(replacements["MS PGothic"], "A");
});

test("missing fonts list each lacked or replaced family once, without slot or imported families", () => {
  const files = [{ path: "/imported.ttf", families: ["Now Imported"], aliases: ["今の字体"] }];
  const rows = missingFonts(
    ["Commercial", "commercial", "ＭＳ ゴシック", "Now Imported", "今の字体", "Chosen"],
    { chosen: "Target", Earlier: "Other" },
    files,
  );
  assert.deepEqual(rows, [
    { family: "Commercial", target: null },
    { family: "Chosen", target: "Target" },
    { family: "Earlier", target: "Other" },
  ]);
});
