import test from "node:test";
import assert from "node:assert/strict";
import { SourceConfidence, advanceLine, cleanText, compose, endsDialogue, menuRedraw, remember, replacesHook, restoreSources, sourceKind, surroundings, type Dialogue, type Line } from "./subtitles.ts";
import { dateEdits, mergeTables, syncTables } from "./glossary.ts";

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
  assert.deepEqual(compose(lines, ["A", "B"], []), { text: "海\n「こんにちは」", source: "A + B", at: 40, readyAt: 840 });
  assert.equal(compose(lines, ["B", "A"], [])?.text, "「こんにちは」\n海");
  show("B", "夜が明けた。", 1200);
  assert.equal(compose(lines, ["A", "B"], [])?.text, "夜が明けた。");
});

// spec: HOST-OVL-10, HOST-OVL-11
test("automatic translation counts dialogue candidates without startup captions, menu bars or paths", () => {
  const line = { source: "A", signature: "a", text: "空の色", hook: false, manual: false, settleMs: 500 };
  assert.equal(sourceKind(line, false), "preview");
  assert.equal(sourceKind({ ...line, text: "晴れたね。" }, false), "candidate");
  assert.equal(sourceKind({ ...line, text: "晴れたね。" }, true), "ignore");
  assert.equal(sourceKind({ ...line, hook: true }, true), "candidate");
  assert.equal(sourceKind({ ...line, hook: true, text: "Voice\\音声" }, false), "ignore");
  assert.equal(sourceKind({ ...line, hook: true, text: "Menu01" }, false), "ignore");
  for (const text of ["「……！？」", "「OK！」", "「A棟？」", "OK!"]) {
    const reply = { ...line, hook: true, text };
    assert.equal(sourceKind(reply, false), "ignore");
    assert.equal(sourceKind(reply, false, true), "candidate");
  }
  assert.equal(sourceKind({ ...line, hook: true, text: "C:/音声/OK！" }, false, true), "ignore");
});

// spec: HOST-OVL-10
test("another hook cannot replace dialogue with missing glyphs in the same burst", () => {
  const line = { source: "A", text: "今日は空が青い。", signature: "a", at: 0, readyAt: 1500 };
  assert.equal(replacesHook(line, "日空青。", 20), false);
  assert.equal(replacesHook(line, "日そら空あお青い", 20), false);
  assert.equal(replacesHook(line, "青い。", 300), true);
  assert.equal(replacesHook(line, "行こう。", 20), true);
  assert.equal(replacesHook({ ...line, text: "日空青。" }, line.text, 20), true);
});

// spec: HOST-OVL-10
test("automatic readings exclude menu bars and collapse uniformly redrawn glyphs", () => {
  const menu = { text: "表示(V)設定(S)終了(F4)", source: "A", signature: "a", hook: false, manual: false, settleMs: 500 };
  assert.equal(menuRedraw([menu]), true);
  assert.equal(menuRedraw([{ ...menu, text: "設定(S)を確認しよう。" }]), false);
  const text = "おおおおききなな空空。。";
  const lines = new Map([["A", { source: "A", text, signature: "a", at: 0, readyAt: 500 }]]);
  assert.equal(compose(lines, ["A"], [], true)?.text, "おおきな空。");
  assert.equal(compose(lines, ["A"], [])?.text, text);
  for (const natural of ["いいえ、いいえ、", "ああっっ", "おおきな空。"]) {
    lines.get("A")!.text = natural;
    assert.equal(compose(lines, ["A"], [], true)?.text, natural);
  }
});

// spec: HOST-OVL-10
test("speaker redraws require evidence on the same hook and keep the manual preview intact", () => {
  const lines = new Map<string, Line>();
  function show(text: string) {
    const change = { source: "A", signature: "a", hook: true, manual: false, settleMs: 500, text };
    lines.set("A", advanceLine(change, lines.get("A"), 0));
    return compose(lines, ["A"], [], true)?.text;
  }
  assert.equal(show("寧寧「こんにちは」"), "寧寧「こんにちは」");
  assert.equal(show("桜井桜井「はいはい」"), "桜井「はいはい」");
  assert.equal(show("海海「やあ」"), "海「やあ」");
  assert.equal(compose(lines, ["A"], [])?.text, "海海「やあ」");
  assert.equal(compose(lines, ["A"], ["repeats"])?.text, "海「やあ」");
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
test("glossary sync keeps the newer edit or removal on both devices", () => {
  const shared = { terms: "星 = star", names: "花 = Hana\n雪 = Yuki\n海 = Umi" };
  const a = dateEdits(shared, { terms: "星 = star\n海 = sea", names: "花 = Hanna" }, 100);
  assert.deepEqual(a.edits, { 花: 100, 雪: 100, 海: 100 });
  const b = dateEdits(shared, { ...shared, names: shared.names.replace("Hana", "Flower") + "\n空 = Sora" }, 200);
  const merged = { terms: "星 = star\n海 = sea", names: "花 = Flower\n空 = Sora" };
  const edits = { 花: 200, 雪: 100, 海: 100, 空: 200 };
  assert.deepEqual(syncTables(a, b), { ...merged, edits });
  assert.deepEqual(syncTables(b, a), { ...merged, edits });
  // Nothing new leaves the tables alone, so a sync doesn't publish again.
  assert.equal(syncTables(a, shared), a);
  // An entry added again after its removal counts as the newer change, even
  // if the other device's clock is ahead.
  const again = dateEdits(a, { ...a, names: "花 = Hanna\n雪 = Yuki" }, 50);
  assert.equal(again.edits?.雪, 101);
  assert.equal(syncTables(a, again).names, "花 = Hanna\n雪 = Yuki");
  // Entries without a date only fill gaps.
  assert.equal(syncTables({ terms: "", names: "花 = A" }, { terms: "空 = sky", names: "花 = B" }).names, "花 = A");
  assert.equal(syncTables({ terms: "", names: "" }, { terms: "空 = sky", names: "" }).terms, "空 = sky");
});

// spec: HOST-OVL-10, HOST-OVL-11
test("history keeps quick replies but coalesces redraws, speaker joins and typewriter previews", () => {
  const line = { source: "A", text: "えっ", at: 100, readyAt: 1600 };
  const next = { ...line, text: "はい。" };
  assert.equal(endsDialogue(line, next, 300), true);
  assert.equal(endsDialogue(line, next, 240), false);
  assert.equal(endsDialogue(line, { ...next, source: "B" }, 240), true);
  assert.equal(endsDialogue(line, { ...line, source: "B + A", text: "海\nえっ" }, 240), false);
  assert.equal(endsDialogue(line, { ...line, text: "えっ？" }, 900), false);
  assert.equal(endsDialogue(line, undefined, 400), true);
  const first = { ...line, text: "えっ。", readyAt: 300, signature: "a" };
  const wrapped = advanceLine({ ...first, hook: true, manual: false, text: "えっ。\nはい。", settleMs: 1500 }, first, 800);
  assert.equal(endsDialogue(first, wrapped, 800), false);
});

// spec: HOST-OVL-11
test("dialogue retains repeated lines in order and drops the oldest line at capacity", () => {
  const history: Dialogue[] = [];
  for (let n = 0; n < 65; n++) remember(history, { source: "A", text: "はい", translation: String(n) });
  assert.equal(history.length, 64);
  assert.equal(history[0]!.translation, "64");
  assert.equal(history.at(-1)!.translation, "1");
});

// spec: HOST-OVL-11
test("automatic selection prefers the original over a glyph redraw with a single final stop", () => {
  const original = { source: "A", signature: "a", text: "おおきな雲。雨が降る。", at: 10, readyAt: 210 };
  const redraw = { source: "B", signature: "b", text: "おおおおききなな雲雲。。雨雨がが降降るる。", at: 0, readyAt: 200 };
  const lines = new Map([["A", original], ["B", redraw]]);
  const candidates = new Set(lines.keys());
  for (const first of candidates) {
    const result = new SourceConfidence().evaluate(lines, candidates, first, 10);
    assert.equal(result.preferred, "A");
    assert.equal(result.competing, false);
  }
  original.at = 151;
  assert.equal(new SourceConfidence().evaluate(lines, candidates, "B", 151).preferred, "B");
});

// spec: HOST-OVL-11
test("source confirmation clears on removal and preserves established dialogue across brief competition", () => {
  const confidence = new SourceConfidence();
  const lines = new Map<string, Line>();
  const candidates = new Set<string>();
  function show(source: string, text: string, at: number) {
    lines.set(source, { source, signature: source, text, at, readyAt: at + 200 });
    candidates.add(source);
    return confidence.evaluate(lines, candidates, "A", at);
  }
  show("A", "「はい。」", 0);
  assert.equal(show("B", "はい", 10).competing, false);
  assert.equal(show("B", "いいえ。", 30).competing, true);
  candidates.delete("B");
  assert.equal(confidence.evaluate(lines, candidates, "A", 50).competing, false);
  for (let i = 1; i <= 10; i++) show("A", i + "行目。", 500 * i);
  assert.deepEqual(show("B", "別の文。", 5300), { preferred: "A", stable: "A", competing: true });
  candidates.delete("B");
  assert.deepEqual(show("A", "続き。", 5800), { preferred: "A", stable: "A", competing: false });
});

// spec: HOST-OVL-11
test("an earlier line brings the translated lines before it and an excerpt its own line", () => {
  const line = (text: string, translation = "", target = "en"): Dialogue => ({ text, source: "", translation, target });
  const [night, noon, rain, morning] = [line("夜", "night"), line("昼"), line("雨", "Regen", "de"), line("朝", "morning")];
  const history = [night, noon, line("昼", "noon"), rain, morning, line("春", "spring")];
  assert.deepEqual(surroundings(history, noon, "en", 4), { turns: [["春", "spring"], ["朝", "morning"]] });
  assert.deepEqual(surroundings(history, noon, "en", 1), { turns: [["朝", "morning"]] });
  assert.deepEqual(surroundings(history, noon, "en", 0), { turns: [] });
  // The current line follows the whole history.
  const live = line("星が光る。");
  assert.deepEqual(surroundings(history, live, "en", 1), { turns: [["夜", "night"]] });
  const word = { ...line("光る"), within: live };
  assert.deepEqual(surroundings(history, word, "en", 4), { turns: [], line: "星が光る。" });
  live.translation = "Stars shine.";
  assert.deepEqual(surroundings(history, word, "en", 4), { turns: [["星が光る。", "Stars shine."]], line: "星が光る。" });
  assert.deepEqual(surroundings(history, word, "en", 0), { turns: [], line: "星が光る。" });
  // A cleared context stays out, though the lines are still on display.
  morning.target = undefined;
  assert.deepEqual(surroundings(history, noon, "en", 4), { turns: [["春", "spring"]] });
  // Selecting everything is the same as translating the line.
  assert.deepEqual(surroundings(history, { ...live, within: live }, "en", 1), { turns: [["夜", "night"]] });
});
