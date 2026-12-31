import assert from "node:assert/strict";
import test from "node:test";
import { bundleQr, pairingLink, pairingQr, scannedPairingLink } from "./pairing-qr.ts";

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
  assert.deepEqual(pairingLink(" " + uri.replace("&p", "\n&p") + "\t"), { uri, fingerprint: "1234567890abcdef1234567890abcdef", address: "192.0.2.1:12345" });
  for (const bad of [uri.slice(0, -1), uri.replace("v2", "v1"), uri.replace("12345&", "65536&"),
    uri.replace("AAAABBBB", "123"), uri + "&h=other", "https://example.invalid"]) {
    assert.equal(pairingLink(bad), null);
  }
});

// spec: HOST-SAVE-9
test("camera and external links require an exact ASCII payload and preview the fingerprint", () => {
  const fingerprint = "1234567890abcdef1234567890abcdef";
  const uri = "hitode-pair://v2?h=2001:db8::1&p=80&k=AAAA-BBBB&fp=" + fingerprint.toUpperCase();
  assert.deepEqual(scannedPairingLink(uri), { uri, fingerprint, address: "[2001:db8::1]:80" });
  const limit = uri.replace("2001:db8::1", "a".repeat(512 - uri.length + "2001:db8::1".length));
  assert.ok(scannedPairingLink(limit));
  for (const bad of [limit.replace("h=", "h=a"), " " + uri, uri + "\n", uri + "&extra=1",
    uri.replace("2001", "例"), uri.replace("80&", "0&"), uri.replace("AAAA", "UAAA"),
    uri.replace("?h", "??h"), uri.replace("h=", "h=user@"), uri.replace("&k", "&p")]) {
    assert.equal(scannedPairingLink(bad), null);
  }
});

// spec: HOST-SAVE-22
test("repository QR accepts only bounded local transfer links", async () => {
  const uri = "hitode-cloud://v2e#abcd-123_";
  assert.match(await bundleQr(uri.padEnd(2000, "X")), /^data:image\/gif;base64,/);
  assert.ok(await bundleQr(uri.replace("2e", "2")));
  for (const bad of [uri.padEnd(2001, "X"), uri + "\n", uri + "例", "https://example.invalid", "hitode-cloud://v2#"]) {
    assert.equal(await bundleQr(bad), "");
  }
});
