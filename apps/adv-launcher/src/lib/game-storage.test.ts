import assert from "node:assert/strict";
import test from "node:test";
import { isAssociatedManagedCopy, isStaleManagedCopy } from "./managed-copy.ts";

// spec: HOST-LIB-7
test("only a matching old iOS container path protects a missing game copy from cleanup", () => {
  const current = "/private/var/mobile/Containers/Data/Application/current/Library/Application Support/org.hitode.launcher/imports/copy-id";
  const old = "/private/var/mobile/Containers/Data/Application/old/Library/Application Support/org.hitode.launcher/imports/copy-id/Game";
  assert.equal(isStaleManagedCopy(current, old), true);
  assert.equal(isStaleManagedCopy(current + "/Game", old), true);
  assert.equal(isStaleManagedCopy(current + "/Game", old + "/nested"), true);
  assert.equal(isStaleManagedCopy(current + "/Game", old + "/imports/sub"), true);
  assert.equal(isStaleManagedCopy(current, current + "/Game"), false);
  assert.equal(isStaleManagedCopy(current, old.replace("copy-id", "other-id")), false);
  assert.equal(isStaleManagedCopy(current, "Library/Application Support/org.hitode.launcher/imports/copy-id/Game"), false);
  assert.equal(isStaleManagedCopy(current, "relative/Containers/Data/Application/old/Library/Application Support/org.hitode.launcher/imports/copy-id/Game"), false);
  assert.equal(isStaleManagedCopy(current, "/mounted/mac/Library/Application Support/org.hitode.launcher/imports/copy-id/Game"), false);
  assert.equal(isStaleManagedCopy(current, "/private/var/mobile/Containers/Data/Application/old/Library/Application Support/org.hitode.launcher/imports//Game"), false);
  assert.equal(isStaleManagedCopy(current, "/private/var/mobile/Containers/Data/Application/old/Else/Library/Application Support/org.hitode.launcher/imports/copy-id/Game"), false);
  assert.equal(isStaleManagedCopy(current, old + "/../other"), false);
  assert.equal(isStaleManagedCopy(current, "/private/../Containers/Data/Application/old/Library/Application Support/org.hitode.launcher/imports/copy-id/Game"), false);
});

// spec: HOST-LIB-7
test("associated copy matching keeps stale iOS copies visible without matching other offline games", () => {
  const current = "/private/var/mobile/Containers/Data/Application/current/Library/Application Support/org.hitode.launcher/imports/copy-id";
  const old = "/private/var/mobile/Containers/Data/Application/old/Library/Application Support/org.hitode.launcher/imports/copy-id/Game";
  assert.equal(isAssociatedManagedCopy(current, { path: current + "/Game", offline: null }), true);
  assert.equal(isAssociatedManagedCopy(current, { path: old, offline: null }), false);
  assert.equal(isAssociatedManagedCopy(current, { path: old, offline: "missing" }), true);
  assert.equal(isAssociatedManagedCopy(current, { path: current + "/Game", offline: "missing" }), false);
  assert.equal(isAssociatedManagedCopy(current, { path: old, offline: "unlinked" }), false);
  assert.equal(isAssociatedManagedCopy(current, { path: old, offline: "disk" }), false);
});
