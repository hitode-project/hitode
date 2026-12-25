import assert from "node:assert/strict";
import test from "node:test";
import { textLang } from "./text-lang.ts";

test("a title takes the font of the language that has all its characters", () => {
  for (const title of ["純白の島", "夏の終わり", "星空", "Sample Game", "", "髙橋の①日", "森鷗外の庭"]) assert.equal(textLang(title), "ja", title);
  for (const title of ["纯白的岛", "夏天结束时", "终わる夏", "Sample 游戏"]) assert.equal(textLang(title), "zh-Hans", title);
  assert.equal(textLang("妳說的夏天"), "zh-Hant");
});
