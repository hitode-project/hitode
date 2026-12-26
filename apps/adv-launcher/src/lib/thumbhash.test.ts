import assert from "node:assert/strict";
import test from "node:test";
import { decodeThumbHash } from "./thumbhash.ts";

test("decodeThumbHash produces valid RGBA pixels and rejects malformed inputs", () => {
  const decoded = decodeThumbHash("kugFDIQfUHrCRnkgnHUZsSAwqw==");
  assert.ok(decoded);
  assert.ok(decoded.w > 0 && decoded.h > 0 && decoded.w >= decoded.h);
  assert.equal(decoded.rgba.length, decoded.w * decoded.h * 4);
  assert.deepEqual([...decoded.rgba.slice(-4)], [76, 65, 58, 255]);
  const portrait = decodeThumbHash("AAugISw3Qk1YY255hI+apbC7xtHc5/L9CBMeKTQ/");
  assert.ok(portrait);
  assert.deepEqual([portrait.w, portrait.h], [19, 32]);
  const middle = 16 * portrait.w * 4;
  assert.deepEqual([...portrait.rgba.slice(middle, middle + 4)], [0, 92, 0, 128]);
  assert.equal(decodeThumbHash(""), null);
  assert.equal(decodeThumbHash("abc"), null);
});
