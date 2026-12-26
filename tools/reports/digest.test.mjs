import assert from "node:assert/strict";
import test from "node:test";
import { digestFields, sendDigest } from "./digest.mjs";

const scheduled = Date.parse("2027-01-01T01:00:00Z");
const start = Date.parse("2026-12-30T16:00:00Z");
const end = Date.parse("2026-12-31T16:00:00Z");
const report = {
  platform: { os: "android", model: "private model" },
  issues: ["crash", "crash", "freeze"],
  note: "private note",
};

function item(time, size = 100, customMetadata = digestFields(report)) {
  return { key: "v3/item.json", size, uploaded: new Date(time), customMetadata };
}

function fixture(...pages) {
  const claims = new Set();
  const messages = [];
  return {
    messages, claims,
    DIGEST_TO: "recipient",
    DAILY_MAIL: { async send(message) { messages.push(message); } },
    REPORTS: {
      async list({ cursor = "0", include }) {
        assert.deepEqual(include, ["customMetadata"]);
        const i = Number(cursor);
        return { objects: pages[i], truncated: i + 1 < pages.length, cursor: String(i + 1) };
      },
      async get() { return { size: 100, json: async () => report }; },
      async put(key, data, options) {
        assert.equal(options.onlyIf.get("If-None-Match"), "*");
        if (claims.has(key)) return null;
        claims.add(key);
        return { key };
      },
      async delete(key) { claims.delete(key); },
    },
  };
}

// spec: REPORT-SEND-3
test("empty days and withdrawn reports never send or claim a digest", { timeout: 1000 }, async () => {
  for (const entries of [[], [item(start - 1), item(start, 0), item(end)]]) {
    const env = fixture(entries);
    await sendDigest(env, scheduled);
    assert.equal(env.messages.length, 0);
    assert.equal(env.claims.size, 0);
  }
});

// spec: REPORT-SEND-3
test("pagination, UTC+8 boundaries and concurrent triggers produce one private summary", { timeout: 1000 }, async () => {
  const env = fixture([item(start - 1), item(start)], [item(end - 1, 100, {}), item(end)]);
  await Promise.all([sendDigest(env, scheduled), sendDigest(env, scheduled)]);
  assert.equal(env.messages.length, 1);
  const [mail] = env.messages;
  assert.equal(mail.to, env.DIGEST_TO);
  assert.match(mail.subject, /2026-12-31 新增 2 份/);
  assert.match(mail.text, /闪退  2 份/);
  assert.match(mail.text, /卡死  2 份/);
  assert.match(mail.text, /Android  2 份/);
  assert.doesNotMatch(JSON.stringify(mail), /private|item\.json/);
});

// spec: REPORT-SEND-3
test("failed delivery releases the daily claim for a retry", { timeout: 1000 }, async () => {
  const env = fixture([item(start)]);
  const send = env.DAILY_MAIL.send;
  env.DAILY_MAIL.send = async () => { throw new Error("failure"); };
  await assert.rejects(sendDigest(env, scheduled), /delivery failed/);
  env.DAILY_MAIL.send = send;
  await sendDigest(env, scheduled);
  assert.equal(env.messages.length, 1);
});
