import assert from "node:assert/strict";
import test from "node:test";
import { mergedGlobals, portableGlobals, portableOverrides } from "./portable-settings.ts";

// spec: HOST-SAVE-8
test("only portable preferences and safe override values leave the device", () => {
  const prefs = { showFps: false, apiKey: "private", fetchVndb: true, sourcesAsked: true,
    copyImports: true, hideControls: true, syncSubtitles: true, ankiDeck: "private/path",
    subtitleStyle: { lookup: true, apiKey: "private", language: { en: "#ffffff", zh: "private" },
      position: { x: 1, y: 2, path: "private" } } };
  assert.deepEqual(portableGlobals(prefs as Parameters<typeof portableGlobals>[0]), {
    showFps: false, subtitleStyle: { lookup: true, language: { en: "#ffffff" }, source: {}, position: { x: 1, y: 2 } },
  });
  const overrides = { customZoom: 1500, gothic: "private/font", mincho: "font:Example",
    nativeLaunch: {}, launchArguments: {}, fontFiles: ["private"], discs: ["private"] };
  assert.deepEqual(portableOverrides(overrides), { customZoom: 1500, mincho: "font:Example" });
});

// spec: HOST-SAVE-8
test("merged values fill untouched fields without rolling back a concurrent local edit", () => {
  const global = { theme: { updatedAt: 2, value: "dark" as const },
    showFps: { updatedAt: 3, value: true }, sourcesAsked: { updatedAt: 4, value: true } };
  assert.deepEqual(mergedGlobals({ global, games: {} }, { theme: "system" }, { theme: "light" }), { showFps: true });
});
