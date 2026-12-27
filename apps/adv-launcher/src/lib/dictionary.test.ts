import assert from "node:assert/strict";
import test from "node:test";
import { pitchPattern, wordStart } from "./dictionary.ts";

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
