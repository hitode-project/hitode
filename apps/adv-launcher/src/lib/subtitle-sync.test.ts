import assert from "node:assert/strict";
import test from "node:test";
import { glossaryCard } from "./anki.ts";
import { entries, splitEntry } from "./glossary.ts";
import { mergeSubtitles, sharedSettings, sharesSubtitles, subtitlePreferences, type SharedSubtitles } from "./subtitle-sync.ts";
import type { SubtitleOptions } from "./subtitles";
import type { Vocabulary } from "./translation";

const table = (terms: string, stamp: number): Vocabulary => ({ terms, names: "", edits: { "花": stamp } });
const remote = (terms: string, stamp: number): SharedSubtitles => ({
  code: "hook", sources: ["text"], clean: ["ruby"], vocabulary: { en: table(terms, stamp) },
  global: { "lang:en": table(terms, stamp) },
});

// spec: HOST-SAVE-8, HOST-OVL-11
test("the main switch pauses both directions without erasing game choices", () => {
  const setups = new Map([
    ["excluded", { subtitles: { sync: false } }],
    ["configured", { subtitles: { sync: true } }],
  ]);
  const ids = ["new", ...setups.keys()];
  const global = () => remote("花 = flower", 1).global;
  const snapshot = () => subtitlePreferences(true, ids, setups, global);
  assert.deepEqual(Object.keys(snapshot().games), ["new", "configured"]);
  assert.deepEqual(snapshot().global, global());
  const off = { games: {}, global: {} };
  assert.deepEqual(subtitlePreferences(false, ids, setups, () => assert.fail()), off);
  assert.deepEqual(subtitlePreferences(true, ["excluded"], setups, () => assert.fail()), off);
  assert.deepEqual(Object.keys(snapshot().games), ["new", "configured"]);
  assert.equal(sharesSubtitles(true), true);
  assert.equal(sharesSubtitles(true, { sync: false }), false);
  assert.equal(sharesSubtitles(false, { sync: true }), false);
  assert.equal(sharesSubtitles(false), false);
});

// spec: HOST-SAVE-8, HOST-OVL-11, HOST-OVL-13
test("a first sync supplies a card entry and later removals survive stale peers", () => {
  const setup: { subtitles?: SubtitleOptions; vocabulary?: Record<string, Vocabulary> } = {};
  const global: Record<string, Vocabulary> = {};
  const old = remote("花 = flower", 1);
  const recent = remote("花 = blossom", 2);
  mergeSubtitles(setup, global, [recent, old]);
  assert.deepEqual(setup.subtitles, { code: "hook", sources: ["text"], clean: ["ruby"] });
  assert.deepEqual(global, recent.global);
  const row = entries(setup.vocabulary!.en!).get("花")!.row;
  const { original, translation } = splitEntry(row);
  const note = glossaryCard(original, translation, "Test");
  assert.equal(note.word, "花");
  assert.equal(note.translation, "blossom");
  mergeSubtitles(setup, global, [remote("", 3), recent, old]);
  assert.equal(entries(setup.vocabulary!.en!).size, 0);
  assert.equal(entries(global["lang:en"]!).size, 0);
});

// spec: HOST-SAVE-8, HOST-OVL-11
test("local hooks, layout and provider consent survive sync but only portable settings leave", () => {
  const options: SubtitleOptions = {
    code: "local", autoService: "private", enabled: true, clean: [], position: { x: 1, y: 2 },
  };
  const setup = { subtitles: structuredClone(options) };
  mergeSubtitles(setup, {}, [remote("花 = flower", 1)]);
  assert.deepEqual(setup.subtitles, options);
  assert.deepEqual(sharedSettings(setup), {
    code: "local", sources: [], clean: [], vocabulary: { en: table("花 = flower", 1) },
  });
});
