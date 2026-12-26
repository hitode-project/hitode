import assert from "node:assert/strict";
import test from "node:test";
import { blankDraft, errorText, imported, matchesTarget, rating, workId, type Remote, type Target } from "./play-records.ts";

const empty: Remote = {
  status: null, score: null, comment: null, private: null, minutes: null,
  recommend: null, spoiler: null, notes: null, started: null, finished: null,
  completion: null, aspects: null, labels: [],
};

// spec: HOST-VNDB-7
test("a rating never sends local text by default and follows each service's scale", () => {
  const draft = { ...blankDraft({}), comment: "draft", score: 8.5 };
  assert.equal(rating("nextmoe", draft, false, empty), null);
  assert.equal(rating("bangumi", draft, false, empty), null);
  assert.deepEqual(rating("nextmoe", draft, false, { ...empty, recommend: "no" }),
    { kind: "rating", score: 90 });
  assert.deepEqual(rating("bangumi", draft, true, { ...empty, status: "doing" }),
    { kind: "rating", score: 90, comment: "draft" });
  assert.deepEqual(rating("vndb", draft, true, empty), { kind: "rating", score: 85 });
  for (const score of [undefined, 0, NaN, 11]) assert.equal(rating("vndb", { ...draft, score }, false, empty), null);
});

// spec: HOST-VNDB-7
test("a remote import keeps other services' fields and never manufactures sessions", () => {
  const draft = { ...blankDraft({ "2026-01-02": 0, "2026-01-05": 31 }), comment: "keep" };
  assert.deepEqual(imported(draft, { ...empty, score: 91, minutes: 300, notes: "list only" }),
    { ...draft, score: 9.1, notes: "list only", started: "2026-01-05" });
  assert.equal(draft.score, undefined);
  const local = { ...draft, spoiler: "serious" as const, notes: "private notes" };
  for (const text of ["", "  ", "\n\t"]) {
    assert.deepEqual(imported(local, { ...empty, notes: text, comment: text, spoiler: "none" }), local);
  }
  assert.deepEqual(imported(local, { ...empty, comment: "new review", spoiler: "portion" }),
    { ...local, comment: "new review", spoiler: "portion" });
});

// spec: HOST-VNDB-7
test("background consent cannot be reused by a different account, game, or work", () => {
  const target: Target = { gameId: "g1", source: "nextmoe", revision: "connection", work: "10" };
  assert.ok(matchesTarget(target, { ...target }));
  for (const part of [{ gameId: "g2" }, { work: "11" }, { revision: "new" }, { source: "bangumi" as const }]) {
    assert.equal(matchesTarget(target, { ...target, ...part }), false);
  }
  assert.equal(workId({ works: [] }, "bangumi"), undefined);
  assert.equal(errorText("example secret"), errorText("unknown"));
});
