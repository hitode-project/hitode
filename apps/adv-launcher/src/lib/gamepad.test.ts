import assert from "node:assert/strict";
import test from "node:test";
import { KEY_CATALOG } from "./key-layouts.ts";
import {
  BUILTIN_REV,
  defaultGamepadConfig,
  dpadPresetBindings,
  effectiveButtonSlot,
  findKeyCategory,
  glyphsForDevice,
  isBuiltinModified,
  navButtonsForDevice,
  normalizeGamepadConfig,
  resolveEffectiveProfileId,
  type GamepadConfig,
  type GamepadDevice,
} from "./gamepad.ts";

test("profile precedence resolves per-game override, then device default, then global", () => {
  const cfg = defaultGamepadConfig();
  cfg.devices.push({
    id: "dev-8bitdo",
    name: "8BitDo Micro",
    detectedStyle: "xbox",
    glyphOverride: "switch",
    swapConfirmCancel: true,
    defaultProfileId: "mouseOnly",
  });
  cfg.gameProfiles.g1 = "action";

  assert.equal(resolveEffectiveProfileId(cfg, "dev-8bitdo", "g1"), "action");
  assert.equal(resolveEffectiveProfileId(cfg, "dev-8bitdo", "g2"), "mouseOnly");
  assert.equal(resolveEffectiveProfileId(cfg, "unknown", "g2"), "adv");
});

test("confirm/cancel swap and glyph override resolve independently per device", () => {
  const dev: GamepadDevice = {
    id: "dev-8bitdo",
    name: "8BitDo Micro",
    detectedStyle: "xbox",
    glyphOverride: "switch",
    swapConfirmCancel: true,
    defaultProfileId: null,
  };
  assert.equal(glyphsForDevice(dev).east.glyph, "A");
  assert.equal(glyphsForDevice(dev).south.glyph, "B");
  assert.equal(effectiveButtonSlot("south", true), "east");
  assert.equal(effectiveButtonSlot("east", true), "south");
  assert.equal(effectiveButtonSlot("west", true), "west");

  // UI hint buttons resolve style override and confirm/cancel swap together.
  const navBtns = navButtonsForDevice(dev);
  assert.equal(navBtns.style, "switch");
  assert.equal(navBtns.confirm, "east");
  assert.equal(navBtns.cancel, "south");
  assert.equal(glyphsForDevice(dev)[navBtns.confirm].glyph, "A");
  assert.equal(glyphsForDevice(dev)[navBtns.cancel].glyph, "B");

  const psDev: GamepadDevice = {
    id: "dev-ps",
    name: "DualSense",
    detectedStyle: "ps",
    glyphOverride: "auto",
    swapConfirmCancel: false,
    defaultProfileId: null,
  };
  const psNav = navButtonsForDevice(psDev);
  assert.equal(psNav.style, "ps");
  assert.equal(psNav.confirm, "south");
  assert.equal(glyphsForDevice(psDev)[psNav.confirm].glyph, "×");
  assert.equal(glyphsForDevice(psDev)[psNav.cancel].glyph, "○");
});

test("isBuiltinModified detects binding and stick changes", () => {
  const cfg = defaultGamepadConfig();
  const adv = cfg.profiles.find((p) => p.id === "adv")!;
  assert.equal(isBuiltinModified(adv), false);

  adv.bindings = { ...adv.bindings, ...dpadPresetBindings("wasd") };
  assert.equal(isBuiltinModified(adv), true);
});

test("findKeyCategory locates keys across all six KEY_CATALOG tabs", () => {
  assert.equal(findKeyCategory({ kind: "vk", vk: 0x0d, label: "Enter" }, KEY_CATALOG), "common");
  assert.equal(findKeyCategory({ kind: "vk", vk: 0x41, label: "A" }, KEY_CATALOG), "alpha");
  assert.equal(findKeyCategory({ kind: "vk", vk: 0x1dc, label: "JIS ¥" }, KEY_CATALOG), "symbol");
  assert.equal(findKeyCategory({ kind: "vk", vk: 0x7c, label: "F13" }, KEY_CATALOG), "fn");
  assert.equal(findKeyCategory({ kind: "vk", vk: 0x67, label: "Num 7" }, KEY_CATALOG), "numpad");
  assert.equal(findKeyCategory({ kind: "mouse", button: "left", label: "左键" }, KEY_CATALOG), "system");
});

test("normalizeGamepadConfig clamps cursor speed and drops dangling profile references", () => {
  const cfg = defaultGamepadConfig();
  cfg.profiles[0]!.cursorSpeed = 9.9;
  cfg.gameProfiles.g1 = "deleted-profile";
  cfg.devices.push({
    id: "d1",
    name: "Pad",
    detectedStyle: "ps",
    glyphOverride: "auto",
    swapConfirmCancel: false,
    defaultProfileId: "deleted-profile",
  });
  const normalized = normalizeGamepadConfig(cfg);
  assert.equal(normalized.profiles[0]!.cursorSpeed, 2.0);
  assert.equal(normalized.gameProfiles.g1, undefined);
  assert.equal(normalized.devices[0]!.defaultProfileId, null);
});

test("a saved visual novel preset adopts the four-way keys stick only while it holds the old sticks", () => {
  const old = defaultGamepadConfig();
  const adv = old.profiles.find((p) => p.id === "adv")!;
  adv.leftStick = "cursor";
  adv.rightStick = "wheel";
  delete adv.bindings.lsLeft;
  const legacy = { ...old, builtinRev: undefined } as unknown as GamepadConfig;

  const migrated = normalizeGamepadConfig(legacy);
  const next = migrated.profiles.find((p) => p.id === "adv")!;
  assert.equal(migrated.builtinRev, BUILTIN_REV);
  assert.equal(next.leftStick, "keys");
  assert.equal(next.rightStick, "cursor");
  assert.deepEqual(next.bindings.lsLeft?.binding, { kind: "mouse", button: "left", label: "左键" });
  assert.equal(isBuiltinModified(next), false);

  // Once adopted, choosing the old sticks again sticks.
  next.leftStick = "cursor";
  next.rightStick = "wheel";
  const again = normalizeGamepadConfig(migrated).profiles.find((p) => p.id === "adv")!;
  assert.equal(again.leftStick, "cursor");
  assert.equal(isBuiltinModified(again), true);
});

test("the visual novel L2 moves to the quick radial unless rebound", () => {
  for (const [l2, expected] of [
    [{ kind: "wheel", notches: 1, label: "滚轮 ↑" }, "radial"],
    [{ kind: "vk", vk: 0x09, label: "Tab" }, undefined],
  ] as const) {
    const cfg = defaultGamepadConfig();
    cfg.builtinRev = 1;
    cfg.profiles.find((p) => p.id === "adv")!.bindings.l2 = { binding: l2, latch: false };
    const adv = normalizeGamepadConfig(cfg).profiles.find((p) => p.id === "adv")!;
    const binding = adv.bindings.l2!.binding;
    assert.equal(binding.kind === "sys" ? binding.sys : undefined, expected);
  }
});

test("the visual novel R2 slows the cursor unless rebound", () => {
  for (const [r2, expected] of [
    [{ kind: "wheel", notches: -1, label: "滚轮 ↓" }, "fine"],
    [{ kind: "vk", vk: 0x20, label: "Space" }, undefined],
  ] as const) {
    const cfg = defaultGamepadConfig();
    cfg.builtinRev = 2;
    cfg.profiles.find((p) => p.id === "adv")!.bindings.r2 = { binding: r2, latch: false };
    const adv = normalizeGamepadConfig(cfg).profiles.find((p) => p.id === "adv")!;
    const binding = adv.bindings.r2!.binding;
    assert.equal(binding.kind === "sys" ? binding.sys : undefined, expected);
  }
});

test("isBuiltinModified sees a changed stick key binding", () => {
  const adv = defaultGamepadConfig().profiles.find((p) => p.id === "adv")!;
  adv.bindings.lsDown = { binding: { kind: "vk", vk: 0x0d, label: "Enter" }, latch: false };
  assert.equal(isBuiltinModified(adv), true);
});
