import assert from "node:assert/strict";
import test from "node:test";
import { persistLocale, queueLaunchEdit, validGuid, sharedLocale, activeCustomProfile, customLocaleProfiles, type LocaleProfile } from "./locale-profiles.ts";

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

// spec: HOST-LIB-14
test("GUID drafts preserve case and shared choices retire only legacy locale options", () => {
  const guid = profiles[3]!.guid.toUpperCase();
  const legacy = { workingDirectory: "bin", localeEmulator: "old", useGlobalLocale: true, localeProfile: "bad" };
  assert.equal(activeCustomProfile([{ ...profiles[3]!, guid }], guid.toLowerCase(), true)?.guid, guid);
  for (const value of ["", "bad", guid.slice(1), guid.replace("-", "a")]) {
    assert.equal(validGuid(value), false);
    assert.deepEqual(sharedLocale(legacy, value), { workingDirectory: "bin" });
  }
  assert.deepEqual(sharedLocale(legacy, guid), { workingDirectory: "bin", localeProfile: guid });
});

// spec: HOST-LIB-14
test("queued edits stay with their game, compensate rejected writes and continue", async () => {
  let game = "a";
  const events: string[] = [];
  const edit = (id: string, fail: boolean) => queueLaunchEdit(id, () =>
    persistLocale(true, null, 936, 932,
      async enabled => { events.push(id + enabled); },
      async cp => { if (fail) throw Error("page"); events.push(id + cp); },
      () => events.push(id + "saved")));
  const first = edit(game, true);
  const second = edit(game, false);
  game = "b";
  await assert.rejects(first, /page/);
  await second;
  assert.deepEqual(events, ["atrue", "anull", "atrue", "a936", "asaved"]);
  events.length = 0;
  await assert.rejects(persistLocale(true, false, 936, 932,
    async v => { events.push(String(v)); }, async v => { events.push(String(v)); },
    () => { throw Error("storage"); }), /storage/);
  assert.deepEqual(events, ["true", "936", "932", "false"]);
});
