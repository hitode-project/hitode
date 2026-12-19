import test from "node:test";
import assert from "node:assert/strict";
import { advanceLine, cleanText, compose, remember, restoreSources, type Dialogue, type Line } from "./subtitles.ts";
import { mergeTables } from "./glossary.ts";

// spec: HOST-OVL-10
test("source restoration ignores display indices and rejects ambiguous signatures", () => {
  const lines = new Map<string, Line>();
  const line = { at: 0, readyAt: 500, signature: "face", text: "海" };
  lines.set("GDI 8", { ...line, source: "GDI 8" });
  assert.deepEqual(restoreSources(lines, ["face"]), ["GDI 8"]);
  assert.deepEqual(restoreSources(lines, ["face", "face"]), ["", ""]);
  lines.set("GDI 9", { ...line, source: "GDI 9" });
  assert.deepEqual(restoreSources(lines, ["face"]), [""]);
  assert.equal(compose(lines, ["GDI 8", ""], []), undefined);
});

// spec: HOST-OVL-10
test("a typewriter burst retains the speaker in either order but later narration does not", () => {
  const lines = new Map<string, Line>();
  function show(source: string, text: string, at: number) {
    const change = { source, signature: source, text, manual: false, hook: true, settleMs: 500 };
    lines.set(source, advanceLine(change, lines.get(source), at));
  }
  show("A", "海", 0);
  show("B", "「こ", 40);
  show("B", "「こんにちは」", 340);
  assert.deepEqual(compose(lines, ["A", "B"], []), { text: "海\n「こんにちは」", source: "A + B", readyAt: 840 });
  assert.equal(compose(lines, ["B", "A"], [])?.text, "「こんにちは」\n海");
  show("B", "夜が明けた。", 1200);
  assert.equal(compose(lines, ["A", "B"], [])?.text, "夜が明けた。");
});

// spec: HOST-OVL-10
test("cleanup is optional and preserves legitimate double kana and line breaks", () => {
  const raw = "\u0002{朝/あさ}\r\n｜学校《がっこう》<ruby>海<rt>うみ</rt></ruby>";
  assert.equal(cleanText(raw, []), raw);
  assert.equal(cleanText(raw, ["controls", "ruby"]), "朝\n学校海");
  assert.equal(cleanText("おおおおいい\nあっという間\nあっという間\n青空青空", ["repeats"]), "おおい\nあっという間\n青空");
});

// spec: HOST-OVL-11
test("personal entries win across term and name tables, including variants with spaces", () => {
  assert.deepEqual(mergeTables(
    { terms: "星 = star", names: "青 空 ＝ Sora" },
    { terms: "青空 = sky\n夏 = summer", names: "星 = Hoshi\n雪 = Yuki" },
  ), { terms: "星 = star\n夏 = summer", names: "青 空 ＝ Sora\n雪 = Yuki" });
});

// spec: HOST-OVL-11
test("dialogue retains repeated lines in order and drops the oldest line at capacity", () => {
  const history: Dialogue[] = [];
  for (let n = 0; n < 65; n++) remember(history, { source: "A", text: "はい", translation: String(n) });
  assert.equal(history.length, 64);
  assert.equal(history[0]!.translation, "64");
  assert.equal(history.at(-1)!.translation, "1");
});
