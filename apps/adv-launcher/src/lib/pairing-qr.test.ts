import assert from "node:assert/strict";
import test from "node:test";
import { pairingLink, pairingQr } from "./pairing-qr.ts";

// spec: HOST-SAVE-9
test("pairing QR images are local and change with the single-use code", async () => {
  const uri = "hitode-pair://v2?h=192.0.2.1&p=12345&k=AAAABBBB&fp=1234567890abcdef1234567890abcdef";
  const first = await pairingQr(uri);
  assert.match(first, /^data:image\/gif;base64,/);
  assert.notEqual(first, await pairingQr(uri.replace("AAAABBBB", "AAAACCCC")));
  assert.equal(await pairingQr("https://example.invalid"), "");
  assert.equal(await pairingQr(uri + "\n"), "");
});

// spec: HOST-SAVE-9
test("pasted links strip wrapping whitespace and preview only the destination", () => {
  const uri = "hitode-pair://v2?h=192.0.2.1&p=12345&k=AAAABBBB&fp=1234567890abcdef1234567890abcdef";
  assert.deepEqual(pairingLink(" " + uri.replace("&p", "\n&p") + "\t"), { uri, address: "192.0.2.1:12345" });
  for (const bad of [uri.slice(0, -1), uri.replace("v2", "v1"), uri.replace("12345&", "65536&"),
    uri.replace("AAAABBBB", "123"), uri + "&h=other", "https://example.invalid"]) {
    assert.equal(pairingLink(bad), null);
  }
});
