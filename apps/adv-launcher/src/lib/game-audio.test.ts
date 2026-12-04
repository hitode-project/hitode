import assert from "node:assert/strict";
import test from "node:test";
import { clampVolume, resolveGameAudio } from "./game-audio.ts";

test("resolveGameAudio falls back to launcher defaults when a game has no saved audio", () => {
  assert.deepEqual(resolveGameAudio(undefined, { volume: 70, muted: false }), {
    volume: 70,
    muted: false,
  });
  assert.deepEqual(resolveGameAudio({}, { volume: 45, muted: true }), {
    volume: 45,
    muted: true,
  });
});

test("resolveGameAudio keeps per-game volume and mute independent, including zero volume", () => {
  const fallback = { volume: 70, muted: false };
  assert.deepEqual(resolveGameAudio({ volume: 0, muted: false }, fallback), {
    volume: 0,
    muted: false,
  });
  assert.deepEqual(resolveGameAudio({ volume: 85, muted: true }, fallback), {
    volume: 85,
    muted: true,
  });
  assert.deepEqual(resolveGameAudio({ volume: 120 }, fallback), {
    volume: 100,
    muted: false,
  });
});

test("clampVolume bounds out-of-range and non-finite inputs", () => {
  assert.equal(clampVolume(-5), 0);
  assert.equal(clampVolume(150), 100);
  assert.equal(clampVolume(33.6), 34);
  assert.equal(clampVolume(Number.NaN), 70);
});
