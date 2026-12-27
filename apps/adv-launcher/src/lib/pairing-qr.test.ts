import assert from "node:assert/strict";
import test from "node:test";
import { pairingQr } from "./pairing-qr.ts";

// spec: HOST-SAVE-9
test("pairing QR images are local and change with the single-use code", async () => {
  const uri = "hitode-pair://v2?h=192.0.2.1&p=12345&k=AAAABBBB&fp=1234567890abcdef1234567890abcdef";
  const first = await pairingQr(uri);
  assert.match(first, /^data:image\/gif;base64,/);
  assert.notEqual(first, await pairingQr(uri.replace("AAAABBBB", "AAAACCCC")));
  assert.equal(await pairingQr("https://example.invalid"), "");
  assert.equal(await pairingQr(uri + "\n"), "");
});
