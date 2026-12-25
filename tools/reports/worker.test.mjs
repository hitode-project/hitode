// Run only against Wrangler's local R2 emulator.
import assert from "node:assert/strict";
import { createHash, randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import test from "node:test";
import { fakeReportBase } from "../../apps/adv-launcher/src/lib/fake-report.ts";
import { buildReport, PERF_ISSUES } from "../../apps/adv-launcher/src/lib/report.ts";

const endpoint = "http://127.0.0.1:8792/v1/reports";
const report = {
  schema: "hitode.report/3",
  dedupe_key: "0123456789abcdef",
  app: { version: "0.1.0", build: "abcd123", channel: "preview" },
  game: { exe_sha256: "ab".repeat(32), exe_size: 42, codepage: 932, timestamp: 0, image_size: 64 },
  platform: {
    os: "macos", os_major: "26", model: "Example",
    graphics: { api: "metal", name: "Example", vendor: "apple", device: "Example", driver: "26", tier: "metal" },
    settings: { font_files: 0, font_overrides: 0, discs: 0 },
  },
  outcome: "failed", issues: ["crash"],
};

// spec: REPORT-FMT-2, REPORT-ISSUE-1, REPORT-SEND-1
test("the Worker accepts launcher previews with every performance detail selected", () => {
  const wasm = new WebAssembly.Module(readFileSync(new URL(
    "./target/wasm32-unknown-unknown/release/examples/report_validator.wasm", import.meta.url,
  )));
  function valid(data) {
    const { INPUT, memory, validate } = new WebAssembly.Instance(wasm).exports;
    const bytes = new TextEncoder().encode(JSON.stringify(data));
    new Uint8Array(memory.buffer, INPUT.value, bytes.length).set(bytes);
    return Boolean(validate(bytes.length));
  }
  for (const phone of [true, false]) {
    const base = fakeReportBase({ id: "example", codepage: 932 }, phone);
    const draft = buildReport(base, { situation: "stutter", perfIssues: PERF_ISSUES });
    assert.equal(valid({ ...draft, perf_issues: [] }), true);
    assert.deepEqual(draft.perf_issues, PERF_ISSUES);
    assert.equal(valid(draft), true);
    assert.equal(valid({ ...draft, perf_issues: [...PERF_ISSUES, "stutter"] }), false);
  }
});

// spec: REPORT-SEND-1, REPORT-SEND-2
test("private, validated submissions are idempotent and stay withdrawn", { timeout: 20000 }, async () => {
  const service = await fetch(endpoint, { method: "HEAD" });
  assert.equal(service.status, 204);
  assert.equal(service.headers.get("X-Hitode-Reports"), report.schema);
  const token = randomBytes(32).toString("hex");
  const id = createHash("sha256").update(token).digest("hex");
  const headers = { Authorization: "Bearer " + token, "Content-Type": "application/json" };
  const post = (data) => fetch(endpoint, { method: "POST", headers, body: JSON.stringify(data) });
  const url = endpoint + "/" + id;
  assert.equal((await post({ ...report, extra: true })).status, 422);
  const saved = await post(report);
  assert.equal(saved.status, 204);
  assert.equal(saved.headers.get("X-Report-Id"), id);
  assert.equal((await post(report)).status, 204);
  assert.equal((await post({ ...report, note: "different" })).status, 409);
  assert.equal((await fetch(url)).status, 404);
  assert.equal((await fetch(url, { method: "DELETE" })).status, 401);
  assert.equal((await fetch(url, { method: "DELETE", headers: { Authorization: "Bearer " + "a".repeat(64) } })).status, 403);
  const remove = () => fetch(url, { method: "DELETE", headers });
  assert.equal((await remove()).status, 204);
  assert.equal((await remove()).status, 204);
  assert.equal((await post(report)).status, 410);
});
