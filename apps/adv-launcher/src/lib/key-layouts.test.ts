import assert from "node:assert/strict";
import test from "node:test";
import {
  clampOpacity,
  clampScale,
  dpadDirections,
  dpadVkMap,
  itemCenter,
  KEY_CATALOG,
  SUBTITLE_BINDINGS,
  defaultPenShortcuts,
  defaultRadialSlots,
  normalizeStoredKeyLayouts,
  pointToNormalized,
  safeBounds,
} from "./key-layouts.ts";
import type { GameLayout } from "./screen.svelte.ts";

test("custom key safe bounds clear cutouts, rounded corners and iOS gesture strips", () => {
  const layout: GameLayout = {
    width: 844,
    height: 390,
    game: { x: 162, y: 0, width: 520, height: 390 },
    cutouts: [{ x: 0, y: 120, width: 34, height: 150 }],
    cornerRadius: 44,
    gestures: { left: 20, right: 20, top: 0, bottom: 21 },
  };
  const ios = safeBounds(layout, 844, 390, false);
  assert.ok(ios.x > 34);
  assert.ok(ios.y + ios.height <= 390 - 21 - 8);

  const android = safeBounds(layout, 844, 390, true);
  assert.ok(android.x > 34);
  assert.ok(android.y + android.height > ios.y + ios.height);
});

test("itemCenter and pointToNormalized keep scaled items inside safe bounds", () => {
  const bounds = { x: 40, y: 12, width: 760, height: 360 };
  const bigKey = {
    id: "k1",
    type: "key" as const,
    rx: 0,
    ry: 1,
    scale: 1.6,
    latch: false,
    binding: { kind: "vk" as const, vk: 0x5a, label: "Z" },
  };
  const placed = itemCenter(bigKey, bounds);
  assert.ok(placed.cx - placed.width / 2 >= bounds.x);
  assert.ok(placed.cy + placed.height / 2 <= bounds.y + bounds.height);

  const norm = pointToNormalized(-50, 999, bigKey, bounds);
  assert.ok(norm.rx > 0 && norm.rx < 0.2);
  assert.ok(norm.ry > 0.8 && norm.ry < 1);
});

test("dpadDirections distinguishes 4-way cardinal from 8-way diagonals", () => {
  assert.deepEqual(dpadDirections(3, -2, 10, true), {
    up: false,
    down: false,
    left: false,
    right: false,
  });
  // Diagonal down-right: 8-way presses both, 4-way picks dominant axis.
  assert.deepEqual(dpadDirections(28, 24, 10, true), {
    up: false,
    down: true,
    left: false,
    right: true,
  });
  assert.deepEqual(dpadDirections(28, 24, 10, false), {
    up: false,
    down: false,
    left: false,
    right: true,
  });
  assert.deepEqual(dpadVkMap("wasd"), { up: 0x57, down: 0x53, left: 0x41, right: 0x44 });
  assert.deepEqual(dpadVkMap("numpad"), { up: 0x68, down: 0x62, left: 0x64, right: 0x66 });
});

test("extended key catalog and storage round-trip symbols, numpad, JIS and middle mouse", () => {
  assert.ok(KEY_CATALOG.symbol.length >= 14);
  assert.ok(KEY_CATALOG.numpad.length >= 18);
  assert.ok(KEY_CATALOG.fn.length >= 30);

  const normalized = normalizeStoredKeyLayouts({
    profiles: [
      {
        id: "quirky",
        name: "Quirky",
        opacity: 0.8,
        autoDim: true,
        items: [
          { id: "ne", type: "key", rx: 0.5, ry: 0.5, scale: 1, latch: false, binding: { kind: "vk", vk: 0x10d, label: "Num ↵" } },
          { id: "ro", type: "key", rx: 0.6, ry: 0.5, scale: 1, latch: false, binding: { kind: "vk", vk: 0x1e2, label: "JIS _" } },
          { id: "mmb", type: "key", rx: 0.7, ry: 0.5, scale: 1, latch: true, binding: { kind: "mouse", button: "middle", label: "中键" } },
          { id: "dp", type: "dpad", rx: 0.2, ry: 0.7, scale: 1, bind: "numpad", eightWay: true },
        ],
      },
    ],
    games: { g1: "quirky" },
  });
  const quirky = normalized.profiles.find((p) => p.id === "quirky");
  assert.equal(quirky?.items.length, 4);
});

test("scale snapping and stored layout normalization preserve built-in presets", () => {
  assert.equal(clampScale(1.015, true), 1);
  assert.equal(clampScale(1.25, true), 1.25);
  assert.equal(clampScale(9, false), 1.6);
  assert.equal(clampOpacity(0.02), 0.15);

  const normalized = normalizeStoredKeyLayouts({
    profiles: [
      {
        id: "user-1",
        name: "My ARPG",
        opacity: 0.7,
        autoDim: false,
        items: [
          {
            id: "a",
            type: "key",
            rx: 0.5,
            ry: 0.5,
            scale: 1.2,
            latch: true,
            binding: { kind: "sys", sys: "menu", label: "菜单" },
          },
        ],
      },
    ],
    games: { g1: "user-1", g2: "missing" },
  });
  assert.equal(normalized.profiles.length, 3);
  assert.equal(normalized.games.g1, "user-1");
  assert.equal(normalized.games.g2, undefined);
  const userItem = normalized.profiles.find((p) => p.id === "user-1")?.items[0];
  assert.equal(userItem?.type, "key");
  if (userItem?.type === "key") {
    // System actions cannot latch even if malformed JSON requested it.
    assert.equal(userItem.latch, false);
  }
});

test("the quick radial loads its defaults and drops slots it cannot run", () => {
  const fresh = normalizeStoredKeyLayouts({ profiles: [], games: {} });
  assert.deepEqual(fresh.radial, defaultRadialSlots());
  assert.deepEqual(fresh.gameRadials, {});

  const stored = normalizeStoredKeyLayouts({
    radial: [
      { binding: { kind: "vk", vk: 0x10, label: "Shift" }, latch: true },
      { binding: { kind: "sys", sys: "radial", label: "快捷轮盘" }, latch: false },
      { binding: { kind: "wheel", notches: -1, label: "滚轮 ↓" }, latch: true },
    ],
    gameRadials: { g1: [null, { binding: { kind: "sys", sys: "menu", label: "菜单" } }], g2: "junk" },
  });
  assert.equal(stored.radial.length, 8);
  assert.deepEqual(stored.radial[0], { binding: { kind: "vk", vk: 0x10, label: "Shift" }, latch: true });
  // The radial cannot hold itself, and a wheel turn cannot lock.
  assert.equal(stored.radial[1], null);
  assert.equal(stored.radial[2]?.latch, false);
  assert.equal(stored.radial[7], null);
  assert.deepEqual(Object.keys(stored.gameRadials), ["g1"]);
  assert.equal(stored.gameRadials.g1?.[1]?.binding.kind, "sys");
});

test("Pencil shortcuts default to a right click and the radial, and keep an emptied one", () => {
  assert.deepEqual(normalizeStoredKeyLayouts({}).pen, defaultPenShortcuts());
  const stored = normalizeStoredKeyLayouts({
    pen: {
      tap: null,
      squeeze: { binding: { kind: "vk", vk: 0x11, label: "Ctrl" }, latch: true },
    },
  });
  assert.equal(stored.pen.tap, null);
  assert.deepEqual(stored.pen.squeeze, { binding: { kind: "vk", vk: 0x11, label: "Ctrl" }, latch: true });
  // The radial is a Pencil shortcut but never one of its own slots.
  const radial = { binding: { kind: "sys", sys: "radial", label: "快捷轮盘" }, latch: false };
  assert.deepEqual(normalizeStoredKeyLayouts({ pen: { tap: radial } }).pen.tap, radial);
  assert.equal(normalizeStoredKeyLayouts({ radial: [radial] }).radial[0], null);
});

// spec: HOST-OVL-11
test("subtitle shortcuts round-trip through the quick wheel and on-screen keys", () => {
  const radial = SUBTITLE_BINDINGS.map(binding => ({ binding, latch: true }));
  const items = SUBTITLE_BINDINGS.map((binding, i) => ({
    id: String(i), type: "key", rx: 0.5, ry: 0.5, scale: 1, latch: false, binding,
  }));
  const stored = normalizeStoredKeyLayouts({ radial, profiles: [{ id: "p", name: "P", items }] });
  assert.deepEqual(stored.profiles.find(p => p.id === "p")?.items.map(item => item.type === "key" && item.binding), SUBTITLE_BINDINGS);
  assert.deepEqual(stored.radial.slice(0, radial.length), SUBTITLE_BINDINGS.map(binding => ({ binding, latch: false })));
  const renamed = normalizeStoredKeyLayouts({ radial: [{ binding: { ...SUBTITLE_BINDINGS[2], label: "旧名" }, latch: false }] });
  assert.deepEqual(renamed.radial[0]?.binding, SUBTITLE_BINDINGS[2]);
});

test("the radial and pen shortcuts can take a screenshot, on-screen keys cannot", () => {
  const shot = { binding: { kind: "sys", sys: "shot", label: "截图" }, latch: false };
  assert.deepEqual(defaultRadialSlots()[1], shot);
  const stored = normalizeStoredKeyLayouts({ radial: [shot], pen: { tap: shot } });
  assert.deepEqual(stored.radial[0], shot);
  assert.deepEqual(stored.pen.tap, shot);
  const key = { id: "k", type: "key", rx: 0.5, ry: 0.5, scale: 1, latch: false, binding: shot.binding };
  const keys = normalizeStoredKeyLayouts({ profiles: [{ id: "p", name: "P", items: [key] }] });
  assert.deepEqual(keys.profiles.find((p) => p.id === "p")?.items, []);
});

test("S Pen air actions ship the planned defaults and a game can keep its own", () => {
  const pen = defaultPenShortcuts();
  assert.equal(pen["air-click"]?.binding.label, "Enter");
  assert.deepEqual(pen["air-double"], { binding: { kind: "vk", vk: 0x11, label: "Ctrl" }, latch: true });
  // A stored set from before the air actions gains them.
  const old = normalizeStoredKeyLayouts({ pen: { tap: null } }).pen;
  assert.equal(old.tap, null);
  assert.deepEqual(old["air-cw"], pen["air-cw"]);
  const stored = normalizeStoredKeyLayouts({ gamePens: { g1: { "air-left": null }, g2: 3 } });
  assert.equal(stored.gamePens.g1?.["air-left"], null);
  assert.deepEqual(stored.gamePens.g1?.["air-right"], pen["air-right"]);
  assert.equal("g2" in stored.gamePens, false);
});
