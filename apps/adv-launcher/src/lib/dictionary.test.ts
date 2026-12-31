import assert from "node:assert/strict";
import test from "node:test";
import { splitEntry } from "./glossary.ts";
import { card, glossaryCard } from "./anki.ts";
import { pitchPattern, wordStart, type Word } from "./dictionary.ts";

// spec: HOST-OVL-12
test("a pitch pattern rises after the first mora and falls once", () => {
  const shape = (reading: string, fall: number) =>
    pitchPattern(reading, fall).map(({ text, high, falls }) => text + (high ? "H" : "L") + (falls ? "\\" : "")).join(" ");
  assert.equal(shape("さくら", 0), "さL くH らH");
  assert.equal(shape("いのち", 1), "いH\\ のL ちL");
  assert.equal(shape("こころ", 2), "こL こH\\ ろL");
  assert.equal(shape("おとこ", 3), "おL とH こH\\");
  // Small kana belong to the mora before them, but っ and ー are their own.
  assert.equal(shape("きょうしつ", 0), "きょL うH しH つH");
  assert.equal(shape("ロケット", 2), "ロL ケH\\ ッL トL");
  assert.equal(shape("", 0), "");
});

// spec: HOST-OVL-12
test("the next word starts after punctuation and line breaks", () => {
  assert.equal(wordStart("「空は\n青い」", 0), 1);
  assert.equal(wordStart("空は\n青い」", 2), 3);
  assert.equal(wordStart("空。」", 1), undefined);
  assert.equal(wordStart("", 0), undefined);
});

// spec: HOST-OVL-13
test("a card quotes the word as written and keeps the first dictionary", () => {
  const word: Word = {
    text: "見上げる", reading: "", spellings: [], length: 4, pitches: [0], frequencies: [],
    definitions: [
      { dictionary: "A", tags: "v1", content: [["to look up"]] },
      { dictionary: "B", tags: "", content: [["other"]] },
      { dictionary: "A", tags: "", content: [["to admire"]] },
    ],
  };
  const made = card(word, "空を見上げた。", 2, { translation: "", source: "Game", current: true });
  assert.deepEqual(made.sentence, ["空を", "見上げた", "。"]);
  assert.deepEqual(made.definitions.map(d => d.content), [[["to look up"]], [["to admire"]]]);
  assert.equal(made.pitches[0]!.map(m => m.text).join(""), "見上げる");
  assert.equal(made.source, "Game");
});

// spec: HOST-OVL-13
test("a glossary card marks the exact original and never requests a screenshot", () => {
  const { original, translation } = splitEntry("白い 花 ＝ a <white> flower = blossom");
  const note = glossaryCard(original, translation, "Test");
  assert.equal(note.word, "白い 花");
  assert.deepEqual(note.sentence, ["", note.word, ""]);
  assert.equal(note.translation, "a <white> flower = blossom");
  assert.equal(note.source, "Test");
  assert.equal(note.current, false);
  assert.equal(splitEntry("no translation").translation, "");
});
