import assert from "node:assert/strict";
import test from "node:test";
import { activeCustomProfile, customLocaleProfiles, type LocaleProfile } from "./locale-profiles.ts";

const profiles: LocaleProfile[] = [
  { name: "Run in Japanese", guid: "e4d12d78-9c61-4f80-9a1e-7a5c8f1b0932", location: "ja-JP", codepage: 932, preset: true },
  { name: "Run in Simplified Chinese", guid: "e4d12d78-9c61-4f80-9a1e-7a5c8f1b0936", location: "zh-CN", codepage: 936, preset: true },
  { name: "Run in Traditional Chinese", guid: "e4d12d78-9c61-4f80-9a1e-7a5c8f1b0950", location: "zh-TW", codepage: 950, preset: true },
  { name: "日文+东7区", guid: "44444444-1234-1234-1234-1234567890ab", location: "ja-JP", codepage: 932, preset: false },
];

test("only non-preset custom profiles appear in the card custom group", () => {
  assert.deepEqual(customLocaleProfiles(profiles).map(p => p.name), ["日文+东7区"]);
});

test("active custom profile resolves unless LE is explicitly disabled", () => {
  const customGuid = "44444444-1234-1234-1234-1234567890ab";
  assert.equal(activeCustomProfile(profiles, customGuid, true)?.name, "日文+东7区");
  assert.equal(activeCustomProfile(profiles, customGuid, undefined)?.name, "日文+东7区");
  assert.equal(activeCustomProfile(profiles, customGuid, false), undefined);
  assert.equal(activeCustomProfile(profiles, profiles[0]!.guid, true), undefined);
});
