import assert from "node:assert/strict";
import test from "node:test";
import type { Game } from "./types";
import { arrowIndex, cardFor, columnChoices, columnsFor, countPlayability, coverSlots, filterByPlayability, lastPlayedGame, moveTo, placeAmong, recentGames, searchTerms, sortGames } from "./arrange.ts";

test("the compact player ignores unplayed games and keeps the first tie", () => {
  const unplayed = { lastPlayed: null };
  const last = { lastPlayed: 42 };
  assert.equal(lastPlayedGame([]), undefined);
  assert.equal(lastPlayedGame([unplayed]), undefined);
  assert.equal(lastPlayedGame([unplayed, { lastPlayed: 6 }, last, { lastPlayed: 42 }]), last);
  assert.equal(lastPlayedGame([{ lastPlayed: 0 }, unplayed])?.lastPlayed, 0);
});

test("Recent keeps the rolling seven days in library order and expires at the boundary", () => {
  const now = Date.UTC(2026, 0, 8, 12);
  const weekAgo = Date.UTC(2026, 0, 1, 12);
  const oldest = { lastPlayed: weekAgo + 1 };
  const newest = { lastPlayed: now };
  const games = [{ lastPlayed: null }, oldest, { lastPlayed: weekAgo }, newest, { lastPlayed: weekAgo - 1 }];
  assert.deepEqual(recentGames(games, now), { items: [oldest, newest], nextChange: now + 1 });
  assert.deepEqual(recentGames(games, now + 1).items, [newest]);
  assert.deepEqual(recentGames(games, Date.UTC(2026, 0, 15, 12)), { items: [], nextChange: Infinity });
  assert.deepEqual(recentGames([newest], now - 1), { items: [], nextChange: now });
});

test("a move in a filtered view keeps hidden games in place", () => {
  const order = ["a", "x", "b", "y", "c"];
  // c dragged before a among the visible a, b, c.
  assert.deepEqual(placeAmong(order, moveTo(["a", "b", "c"], "c", 0), "c"), ["c", "a", "x", "b", "y"]);
  // a dragged to the end lands after the last visible game.
  assert.deepEqual(placeAmong(order, moveTo(["a", "b", "c"], "a", 2), "a"), ["x", "b", "y", "c", "a"]);
  assert.deepEqual(placeAmong(["a"], ["a"], "a"), ["a"]);
});

test("a chosen column count fills the width and survives the grid's own rounding", () => {
  for (const width of [320, 777, 1180]) {
    for (const columns of [2, 3, 5, 8]) {
      assert.equal(columnsFor(width, cardFor(columns, width, 24), 24), columns);
    }
  }
  assert.deepEqual(columnChoices(600, 12, 80, 200), [3, 4, 5, 6]);
});

// spec: HOST-LIB-10
test("dense rows fill earlier gaps visually while keeping library order", () => {
  const wide = [true, true, true, false, false];
  const slots = coverSlots(wide, 3);
  assert.deepEqual(slots.map(({ row, column, span }) => [row, column, span]), [
    [0, 0, 2], [1, 0, 2], [2, 0, 2], [0, 2, 1], [1, 2, 1],
  ]);
  assert.equal(arrowIndex(slots, 0, "ArrowRight"), 3);
  assert.equal(arrowIndex(slots, 3, "ArrowDown"), 4);
  assert.equal(arrowIndex(slots, 4, "ArrowLeft"), 1);
  assert.equal(arrowIndex(slots, 1, "ArrowUp"), 0);
  assert.equal(arrowIndex(slots, 3, "ArrowRight"), 1);
  assert.deepEqual(coverSlots(wide, 1), wide.map((_, row) => ({ row, column: 0, span: 1 })));
});

// spec: HOST-LIB-10
test("each drag target matches the packed grid after dropping at that index", () => {
  for (const columns of [1, 2, 3, 4, 5]) {
    for (let bits = 0; bits < 64; bits++) {
      const wide = Array.from({ length: 6 }, (_, i) => !!(bits & (1 << i)));
      for (const moving of wide.keys()) {
        const targets = coverSlots(wide, columns, moving);
        for (const index of wide.keys()) {
          const reordered = [...wide];
          reordered.splice(index, 0, ...reordered.splice(moving, 1));
          assert.deepEqual(targets[index], coverSlots(reordered, columns)[index]);
        }
      }
    }
  }
});

test("search includes native titles and aliases without matching across fields", () => {
  const terms = searchTerms({
    title: "Summer", brand: "Studio",
    vndb: { id: "v1", title: "夏", alttitle: "NATSU", aliases: ["Another Name"],
      released: null, description: null, developers: [], image: null },
  });
  assert.deepEqual(terms, ["summer", "studio", "夏", "natsu", "another name"]);
  assert.ok(!terms.some((term) => term.includes("merstu")));
  assert.deepEqual(searchTerms({ title: "月", brand: "" }), ["月", ""]);
});

test("filtering a sorted library preserves the original tie order in every mode", () => {
  const items = ["B", "C", "A", "B"].map((title, i) => ({
    title, brand: "Studio", id: String(i), year: 2026, lastPlayed: null,
  })) as Game[];
  const match = (g: Game) => g.title !== "C";
  for (const sort of ["brand", "title", "recent", "year", "custom"] as const) {
    assert.deepEqual(sortGames(items, sort).filter(match), sortGames(items.filter(match), sort));
    assert.deepEqual(sortGames(items, sort).filter(g => g.title === "B").map(g => g.id), ["0", "3"]);
  }
});

test("playability filter and counts separate playable from offline and blocked games", () => {
  const games = [
    { id: "ok", offline: null, blocked: false },
    { id: "disk", offline: "disk", blocked: false },
    { id: "unlinked", offline: "unlinked", blocked: false },
    { id: "perm", offline: null, blocked: true },
  ];
  const playable = (g: (typeof games)[number]) => g.offline === null && !g.blocked;
  assert.deepEqual(countPlayability(games, playable), { all: 4, playable: 1, unplayable: 3 });
  assert.deepEqual(filterByPlayability(games, "all", playable).map((g) => g.id), ["ok", "disk", "unlinked", "perm"]);
  assert.deepEqual(filterByPlayability(games, "playable", playable).map((g) => g.id), ["ok"]);
  assert.deepEqual(filterByPlayability(games, "unplayable", playable).map((g) => g.id), ["disk", "unlinked", "perm"]);
});
