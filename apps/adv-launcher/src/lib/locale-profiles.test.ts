import assert from "node:assert/strict";
import test from "node:test";
import { chooseProfile, localeEnabled, profileForCodepage, supportsLocale, type LocaleProfile } from "./locale-profiles.ts";

const profiles: LocaleProfile[] = [
  { name: "Tokyo", guid: "aa", location: "ja-JP", codepage: 932 },
  { name: "Shanghai", guid: "bb", location: "zh-CN", codepage: 936 },
  { name: "Taipei", guid: "cc", location: "zh-TW", codepage: 950 },
  { name: "Hong Kong", guid: "dd", location: "zh-HK", codepage: 950 },
  { name: "Other", guid: "ee", location: "en-US", codepage: null },
];

// spec: HOST-LIB-14
test("selecting a profile stores the GUID and updates only recognized code pages", () => {
  for (const [guid, expected] of [["AA", 932], ["bb", 936], ["cc", 950], ["ee", null], ["custom", null], ["", null]] as const) {
    const saved: (string | number)[] = [];
    chooseProfile(profiles, guid, value => saved.push(value), cp => saved.push(cp));
    assert.deepEqual(saved, expected ? [guid, expected] : [guid]);
  }
});

// spec: HOST-LIB-14
test("editing encoding matches a profile only for enabled games and keeps a matching variant", () => {
  assert.equal(profileForCodepage(profiles, "", true, 932)?.guid, "aa");
  assert.equal(profileForCodepage(profiles, "aa", true, 936)?.guid, "bb");
  assert.equal(profileForCodepage(profiles, "bb", true, 950)?.guid, "cc");
  assert.equal(profileForCodepage(profiles, "DD", true, 950)?.guid, "dd");
  assert.equal(profileForCodepage(profiles, "aa", false, 936), undefined);
  assert.equal(profileForCodepage(profiles, "custom", true, 932), undefined);
  assert.equal(profileForCodepage(profiles.slice(1), "bb", true, 932), undefined);
  assert.equal(profileForCodepage([], "", true, 932), undefined);
});

// spec: HOST-LIB-14
test("legacy defaults and program paths obey the explicit per-game launch choice", () => {
  const base = { paths: { localeEmulator: "LEProc.exe" }, overrides: {}, defaults: {} };
  assert.equal(localeEnabled(base, false), false);
  assert.equal(localeEnabled(base, true), true);
  const old = { ...base, defaults: { localeEmulator: true } };
  assert.equal(localeEnabled(old, false), true);
  assert.equal(localeEnabled({ ...old, overrides: { localeEmulator: false } }, true), false);
  assert.equal(localeEnabled({ ...base, overrides: { localeEmulator: true } }, false), true);
});

// spec: HOST-LIB-14
test("a neighboring x86 program never qualifies an x64 or missing main program", () => {
  const exes = [
    { path: "Main.exe", arch: "x64" as const, size: 1, codepage: 932 as const, inLibrary: null },
    { path: "Alt.exe", arch: "x86" as const, size: 1, codepage: 932 as const, inLibrary: null },
  ];
  assert.equal(supportsLocale(exes, "main.exe"), false);
  assert.equal(supportsLocale(exes, "ALT.EXE"), true);
  assert.equal(supportsLocale(exes, "missing.exe"), false);
});
