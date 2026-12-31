import assert from "node:assert/strict";
import test from "node:test";
import { displayWinPath } from "./display-path.ts";

// spec: HOST-LIB-14
test("display Windows drive and UNC paths without verbatim prefixes", () => {
  const drive = ["D:", "Games", "Title"].join("\\");
  assert.equal(displayWinPath("\\\\?\\" + drive), drive);
  assert.equal(displayWinPath("\\\\?\\UNC\\nas\\share\\Title"), "\\\\nas\\share\\Title");
  for (const path of [drive, "\\\\nas\\share", "/Games/Title", ""]) {
    assert.equal(displayWinPath(path), path);
  }
});
