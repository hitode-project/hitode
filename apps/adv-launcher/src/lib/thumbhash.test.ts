import assert from "node:assert/strict";
import test from "node:test";
import { decodeThumbHash } from "./thumbhash.ts";

test("decodeThumbHash produces valid RGBA pixels and rejects malformed inputs", () => {
  const decoded = decodeThumbHash("kugFDIQfUHrCRnkgnHUZsSAwqw==");
  assert.ok(decoded);
  assert.ok(decoded.w > 0 && decoded.h > 0 && decoded.w >= decoded.h);
  assert.equal(decoded.rgba.length, decoded.w * decoded.h * 4);
  assert.equal(decodeThumbHash(""), null);
  assert.equal(decodeThumbHash("abc"), null);
});
