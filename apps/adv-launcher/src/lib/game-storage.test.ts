import assert from "node:assert/strict";
import test from "node:test";
import { containsManagedCopy } from "./managed-copy.ts";

test("a copy stays linked when its old iOS container path changes", () => {
  const old = "/private/var/mobile/Containers/Data/Application/old/Library/Application Support/org.hitode.launcher/imports/copy-id/Game";
  const current = "/private/var/mobile/Containers/Data/Application/current/Library/Application Support/org.hitode.launcher/imports/copy-id/Game";
  assert.equal(containsManagedCopy(current, old), true);
  assert.equal(containsManagedCopy(current.slice(0, current.lastIndexOf("/Game")), old), true);
  assert.equal(containsManagedCopy(current, old + "/nested"), true);
  assert.equal(containsManagedCopy(current, old.replace("copy-id", "other-id")), false);
  assert.equal(containsManagedCopy(current, "Library/Application Support/org.hitode.launcher/imports/copy-id/Game"), false);
});
