import assert from "node:assert/strict";
import test from "node:test";
import { containsManagedCopy, isStaleManagedCopy } from "./managed-copy.ts";

// spec: HOST-LIB-7
test("a copy stays linked when its old iOS container path changes", () => {
  const old = "/private/var/mobile/Containers/Data/Application/old/Library/Application Support/org.hitode.launcher/imports/copy-id/Game";
  const current = "/private/var/mobile/Containers/Data/Application/current/Library/Application Support/org.hitode.launcher/imports/copy-id/Game";
  assert.equal(containsManagedCopy(current, old), true);
  assert.equal(containsManagedCopy(current.slice(0, current.lastIndexOf("/Game")), old), true);
  assert.equal(containsManagedCopy(current, old + "/nested"), true);
  assert.equal(containsManagedCopy(current, old.replace("copy-id", "other-id")), false);
  assert.equal(containsManagedCopy(current, "Library/Application Support/org.hitode.launcher/imports/copy-id/Game"), false);
  assert.equal(containsManagedCopy(current, old + "/imports/sub"), true);
  assert.equal(containsManagedCopy(current, "/mounted/mac/Library/Application Support/org.hitode.launcher/imports/copy-id/Game"), false);
  assert.equal(containsManagedCopy(current, "/private/var/mobile/Containers/Data/Application/old/Library/Application Support/org.hitode.launcher/imports//Game"), false);
  assert.equal(containsManagedCopy(current, "/private/var/mobile/Containers/Data/Application/old/Else/Library/Application Support/org.hitode.launcher/imports/copy-id/Game"), false);
  assert.equal(containsManagedCopy(current, old + "/../other"), false);
});

// spec: HOST-LIB-7
test("only a matching old iOS container path protects a missing game copy from cleanup", () => {
  const current = "/private/var/mobile/Containers/Data/Application/current/Library/Application Support/org.hitode.launcher/imports/copy-id";
  const old = "/private/var/mobile/Containers/Data/Application/old/Library/Application Support/org.hitode.launcher/imports/copy-id/Game";
  assert.equal(isStaleManagedCopy(current, old), true);
  assert.equal(isStaleManagedCopy(current, current + "/Game"), false);
  assert.equal(isStaleManagedCopy(current, old.replace("copy-id", "other-id")), false);
  assert.equal(isStaleManagedCopy(current, "relative/Containers/Data/Application/old/Library/Application Support/org.hitode.launcher/imports/copy-id/Game"), false);
});
