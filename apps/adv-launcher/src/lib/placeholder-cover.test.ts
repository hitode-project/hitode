import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { placeholderCover, placeholderHue } from "./placeholder-cover.ts";

test("a placeholder stays the same for one game and varies across the library", () => {
  assert.equal(placeholderCover("game-1"), placeholderCover("game-1"));
  const looks = new Set(Array.from({ length: 1000 }, (_, i) => placeholderCover(`game-${i}`)));
  assert.equal(looks.size, 72);
});

test("each palette and picture has its style and hue", () => {
  const css = readFileSync(new URL("../covers.css", import.meta.url), "utf8");
  for (let i = 0; i < 1000; i++) {
    const cover = placeholderCover(`game-${i}`);
    for (const name of cover.split(" ")) assert.match(css, new RegExp(`^\\.${name} `, "m"));
    assert.equal(typeof placeholderHue(cover), "number");
  }
  assert.equal(placeholderHue(""), undefined);
});
