import assert from "node:assert/strict";
import test from "node:test";
import { dateEdits } from "./glossary.ts";
import { ankiTsv, vocabularyDelta, vocabularyExport } from "./vocabulary-export.ts";

const empty = { names: "", terms: "" };

// spec: HOST-SAVE-8
test("the glossary ID follows the original across edits and reclassification within a work and language", async () => {
  const tables = { names: "星 川＝ Hoshi=kawa ", terms: "星川=duplicate\r\n夜空" };
  const first = await vocabularyExport("work1", "en", tables);
  assert.equal(first.version, 1);
  assert.equal(first.entries.length, 2);
  const [name, term] = first.entries;
  assert.match(name!.id, /^[0-9a-f]{64}$/);
  assert.deepEqual(name, {
    id: name!.id, language: "en", editedAt: 0, kind: "name", original: "星 川", translation: "Hoshi=kawa", deleted: false,
  });
  assert.equal(term!.translation, "");
  const edited = dateEdits(tables, { names: "", terms: "星川=River\n夜空" }, 100);
  const next = await vocabularyExport("work1", "en", edited);
  assert.equal(next.entries[0]!.id, name!.id);
  assert.equal(next.entries[0]!.kind, "term");
  assert.notEqual((await vocabularyExport("work2", "en", edited)).entries[0]!.id, name!.id);
  assert.notEqual((await vocabularyExport("work1", "zh", edited)).entries[0]!.id, name!.id);
});

// spec: HOST-SAVE-8
test("incremental adapters receive newer edits and explicit removals once, even on stale retries", async () => {
  const one = dateEdits(empty, { names: "A=Ada", terms: "B=Book\nC=Can" }, 100);
  const two = dateEdits(one, { names: "A=Ann", terms: "B=Book" }, 90);
  const before = await vocabularyExport("work", "en", one);
  const after = await vocabularyExport("work", "en", two);
  assert.deepEqual(vocabularyDelta(before), before);
  const retry = { ...after, entries: [...before.entries, ...after.entries, ...before.entries] };
  const changes = vocabularyDelta(retry, before);
  assert.deepEqual(changes.entries.map(e => [e.original, e.translation, e.editedAt, e.deleted]), [
    ["A", "Ann", 101, false], ["C", "", 101, true],
  ]);
  assert.deepEqual(vocabularyDelta(retry, after).entries, []);
  assert.deepEqual(vocabularyDelta(before, after).entries, []);
  assert.deepEqual(vocabularyDelta({ version: 1, entries: [] }, after).entries, []);
  assert.doesNotMatch(ankiTsv(retry), /Can|Ada/);
  assert.equal(ankiTsv({ ...changes, entries: changes.entries.filter(e => e.deleted) }), "");
});

// spec: HOST-SAVE-8
test("Anki imports only user glossary fields as plain text with stable first-field IDs", async () => {
  const data = { names: "星\t川=\"Star\"", terms: "+1==2\n@name=-1", dialogue: "hidden", credentials: "hidden" };
  const snapshot = await vocabularyExport("hidden", "en\r\nUS", data);
  assert.doesNotMatch(JSON.stringify(snapshot), /hidden/);
  const lines = ankiTsv(snapshot).trimEnd().split("\n");
  assert.deepEqual(lines.slice(0, 3), [
    "#separator:Tab", "#html:false", "#columns:ID\tOriginal\tTranslation\tKind\tLanguage\tEditedAt",
  ]);
  assert.deepEqual(lines.slice(3).map(row => row.split("\t")), [
    [snapshot.entries[0]!.id, "星 川", '"""Star"""', "name", "en US", "0"],
    [snapshot.entries[1]!.id, "'+1", "'=2", "term", "en US", "0"],
    [snapshot.entries[2]!.id, "'@name", "'-1", "term", "en US", "0"],
  ]);
});
