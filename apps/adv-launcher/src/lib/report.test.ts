import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  buildReport, crashDraft, crashReceipt, emailDraft, gameCrashed, issueDraft, manualSituation, reportText,
  EDITION_LIMIT, ISSUES, NOTE_LIMIT, REPORT_SCHEMA, type ReportBase, type ReportInput,
} from "./report.ts";

const base: ReportBase = {
  dedupe_key: "0123456789abcdef",
  app: { version: "0.1.0", build: "8c048ed6", channel: "preview" },
  platform: {
    os: "macos", os_major: "26", model: "Example1,1",
    graphics: { api: "metal", name: "Example GPU", vendor: "apple", device: "Example GPU", driver: "26", tier: "metal" },
    settings: { upscaler: "off", scaling: "fit", fast_forward: "hold", touch_mode: "direct", font_files: 0, font_overrides: 0, font_smoothing: null, discs: 0 },
  },
  game: { exe_sha256: "ab".repeat(32), exe_size: 1887437, codepage: 932, timestamp: 123, image_size: 8192 },
};
const input: ReportInput = {
  situation: "crash", title: { vndb: "v123", name: "Example", edition: "1.2 patch" }, keepTitle: true,
  perfIssues: [], note: null,
  run: { jit: true, stop: "guest_failure", processes: 1 },
  failure: { kind: "api", api: "d3d9.dll!IDirect3DDevice9::CreateVolumeTexture", source: "abi_stub", stack: ["exe+0x1234"], after: "1m_10m" },
  hang: null,
  diagnostics: null,
  perf: { frame_ms_p50: 16.8, frame_ms_p95: 41.2, frame_ms_p99: 88.5 },
  apiGaps: { called: ["gdiplus.dll!GdipDrawCurve"], imported: ["ole32.dll!CoCreateGuid"] }, timeline: null,
};

// spec: REPORT-SEND-1, REPORT-FMT-3
test("anonymous reports require an edition or an explicit unknown even with a matched title", () => {
  const title = { vndb: "v123", name: "Example" };
  for (const match of [title, null]) {
    for (const blank of ["", "  ", "\t　"]) {
      const draft = reportText(match, blank, "Launch failed");
      assert.equal(draft.canSubmit, false);
      assert.equal(draft.note, "Launch failed");
    }
    assert.equal(reportText(match, "不清楚", "").canSubmit, true);
    assert.equal(reportText(match, "初回版 v1.0，无补丁", "").canSubmit, true);
    assert.equal(reportText(match, "字".repeat(EDITION_LIMIT), "").canSubmit, true);
    assert.equal(reportText(match, "字".repeat(EDITION_LIMIT + 1), "").canSubmit, false);
  }
});

// spec: REPORT-ID-1, REPORT-FMT-3, REPORT-SAVE-2, REPORT-SAVE-5
test("edition and patches survive title removal without duplicating the description in either draft", () => {
  const edition = "Steam v1.2 + Translation v2.0 + Update 3";
  const note = "After loading a save";
  for (const match of [input.title, null]) {
    const text = reportText(match, `  ${edition}   `, `  ${note}  `);
    const report = buildReport(base, { ...input, title: text.title, keepTitle: !!match, note: text.note });
    assert.equal(text.canSubmit, true);
    if (match) {
      assert.deepEqual(report.title, { ...match, edition });
      assert.equal(report.note, note);
    } else {
      assert.equal(report.title, undefined);
      assert.equal(report.note, `Game version and patches · ${edition}\n${note}`);
      assert.doesNotMatch(JSON.stringify(report), /"Example"|v123/);
    }

    const mail = emailDraft(report, "Crash", (key) => key, text.message);
    const issue = issueDraft(report, JSON.stringify(report), text.message);
    const body = new URL(issue.url).searchParams.get("body")!.split("### Report / 报告")[0];
    assert.ok(mail.body.includes(`游戏版本与补丁 · ${edition}\n`));
    assert.ok(body.includes(`### Game version and patches / 游戏版本与补丁\n\n${edition}\n\n`));
    for (const draft of [mail.body, body]) {
      assert.equal(draft.split(edition).length, 2);
      assert.equal(draft.split(note).length, 2);
      if (!match) assert.doesNotMatch(draft, /\bExample\b|v123/);
    }
  }
});

// spec: REPORT-FMT-3, REPORT-SEND-1
test("a title-free report counts the version line against the note limit and never truncates text", () => {
  const edition = "不清楚";
  const versionOnly = reportText(null, edition, "");
  assert.equal(versionOnly.note, "Game version and patches · 不清楚");
  assert.equal(versionOnly.message.note, "");
  const space = NOTE_LIMIT - versionOnly.note!.length - 1;
  const atLimit = "𠮷".repeat(space);
  assert.equal(reportText(null, edition, atLimit).canSubmit, true);
  const excess = reportText(null, edition, atLimit + "尾");
  assert.equal(excess.overflow, 1);
  assert.equal(excess.canSubmit, false);
  assert.ok(excess.note!.endsWith("尾"));
  assert.equal(reportText(input.title, edition, "字".repeat(NOTE_LIMIT)).canSubmit, true);
});

// spec: REPORT-SAVE-5
test("email respects the reviewed fields and keeps report identifiers out of the draft", () => {
  const draft = (fields: ReportInput) => emailDraft(buildReport(base, fields), "Crash", (s) => s);
  const full = draft({ ...input, note: "Starting a new game" });
  assert.equal(full.subject, "[Hitode] Crash Example");
  assert.match(full.body, /1.2 patch/);
  assert.match(full.body, /Starting a new game/);
  const crash = draft({ ...input, keepTitle: false });
  assert.equal(crash.subject, "[Hitode] Crash");
  assert.doesNotMatch(crash.body, /Example|1.2 patch|Starting a new game/);
  assert.ok(!full.body.includes(base.dedupe_key) && !full.body.includes(base.game.exe_sha256));
});

// spec: REPORT-SAVE-4, REPORT-SEND-1
test("a saved crash reopens with the original machine, executable and run evidence", { timeout: 1000 }, () => {
  const archived = buildReport(base, {
    ...input, keepTitle: false, timeline: { frames: 4, end: 9 },
    diagnostics: { graphics: { d3d9_draws: 7 } }, hang: { exec_thread_responsive: true },
  });
  const original = structuredClone(archived);
  const draft = crashDraft(archived);
  const { api_gaps, ...evidence } = draft.summary;
  const fields = { ...evidence, situation: draft.situation, apiGaps: api_gaps, title: null, keepTitle: false, note: null, perfIssues: [] };
  assert.deepEqual(buildReport(draft.base, fields), original);
  const edited = buildReport(draft.base, { ...fields, perf: null, note: "On startup" });
  assert.equal(edited.note, "On startup");
  assert.equal(edited.perf, undefined);
  assert.deepEqual(archived, original);
  const early = crashDraft(buildReport(base, { ...input, situation: "no_start", note: "discard" }));
  assert.equal(early.situation, "no_start");
  assert.equal("note" in early.base, false);
  assert.equal("title" in early.base, false);
});

// spec: REPORT-SEND-1, REPORT-SEND-2
test("only a receipt for the same game and crash marks an archive entry", { timeout: 1000 }, () => {
  const ordinary = { id: "a", gameId: "g1", issue: "crash" as const, created: 100, pending: false };
  const sent = { ...ordinary, id: "b", crashEnded: 99 };
  const pending = { ...sent, id: "c", crashEnded: 101, pending: true };
  const receipts = [ordinary, sent, pending];
  assert.equal(crashReceipt(receipts, "g1", 99), sent);
  assert.equal(crashReceipt(receipts, "g1", 101)?.pending, true);
  assert.equal(crashReceipt(receipts, "g2", 99), undefined);
  assert.equal(crashReceipt(receipts, "g1", 100), undefined);
  assert.equal(crashReceipt([ordinary, pending], "g1", 99), undefined);
});

// spec: REPORT-FMT-2
test("report uses /3 and Rust wire order", { timeout: 1000 }, () => {
  const report = buildReport(base, { ...input, keepTitle: false, situation: "no_start" });
  assert.equal(report.schema, REPORT_SCHEMA);
  assert.deepEqual(Object.keys(report), ["schema", "dedupe_key", "app", "platform", "game", "outcome", "issues", "run", "failure", "perf", "api_gaps"]);
  assert.deepEqual(JSON.parse(JSON.stringify(report)), report);
  assert.equal(report.outcome, "failed");
  assert.deepEqual(report.issues, ["no_start"]);
});
// spec: REPORT-ID-1
test("form omits the title block when its row is unchecked", { timeout: 1000 }, () => {
  assert.deepEqual(buildReport(base, input).title, input.title);
  const report = buildReport(base, { ...input, keepTitle: false });
  assert.equal("title" in report, false);
  const url = new URL(issueDraft(report, JSON.stringify(report, null, 2)).url);
  assert.equal(url.searchParams.get("title"), ISSUES.crash);
  assert.ok(!url.searchParams.get("body")!.includes("vndb.org"));
  assert.ok(!url.searchParams.get("body")!.includes("1.2 patch"));
});
// spec: REPORT-ISSUE-1, REPORT-SAVE-5
test("stutter retains only performance detail; never-run data stays absent", { timeout: 1000 }, () => {
  const report = buildReport(base, { ...input, situation: "stutter", perfIssues: ["loading", "stutter"], timeline: { frame: 10, frames: 4, last_frame: 70, end: 80 } });
  assert.deepEqual(report.perf_issues, ["stutter", "loading"]);
  const draft = emailDraft(report, "Performance", (key) => key);
  assert.match(draft.body, /卡顿 · 加载慢/);
  assert.doesNotMatch(draft.body, /声音断续|快进时卡/);
  assert.equal(draft.subject, "[Hitode] Performance Example");
  assert.equal(report.timeline?.frame, 10);
  assert.equal("perf_issues" in buildReport(base, input), false);
  assert.deepEqual(buildReport(base, { ...input, situation: "ok" }).issues, []);
});
// spec: REPORT-ISSUE-1, REPORT-SAVE-2
test("manual issue template and launcher drafts share version and symptom labels", { timeout: 1000 }, () => {
  const template = readFileSync(new URL("../../../../.github/ISSUE_TEMPLATE/game-issue.yml", import.meta.url), "utf8");
  assert.ok(template.includes("label: Game version and patches / 游戏版本与补丁"));
  const options = template.split("id: symptom")[1].split("validations:")[0].split("options:\n")[1].trim().split("\n").map((line) => line.trim().slice(2));
  assert.deepEqual(options, Object.values(ISSUES));
  for (const situation of Object.keys(ISSUES) as (keyof typeof ISSUES)[]) {
    const note = "推进到第二句\n再点一次就闪退（A + B & C）";
    const report = buildReport(base, { ...input, situation, note });
    const draft = issueDraft(report, JSON.stringify(report, null, 2));
    const url = new URL(draft.url);
    const body = url.searchParams.get("body")!;
    assert.equal(draft.attachReport, false);
    assert.equal(url.searchParams.get("title"), `Example: ${ISSUES[situation]}`);
    assert.equal(url.searchParams.has("template"), false);
    assert.ok(body.includes(`### Symptom / 现象\n\n${ISSUES[situation]}\n\n`));
    assert.ok(body.includes(`### What happened / 发生了什么\n\n${note}\n\n`));
    assert.ok(body.includes("Example (https://vndb.org/v123)"));
    assert.ok(body.includes("1.2 patch"));
    assert.ok(body.includes("### Platform / 平台\n\nmacOS\n\n"));
    assert.ok(body.includes("Example1,1 · Hitode 0.1.0 (8c048ed6)"));
    assert.deepEqual(JSON.parse(body.split("\n```json\n")[1].split("\n```")[0]), report);
  }
});

// spec: REPORT-SAVE-2
test("issue URL keeps reports through 8000 encoded characters, compacts when needed, and omits larger reports", { timeout: 1000 }, () => {
  const report = buildReport(base, { ...input, note: "A note to keep in the issue" });
  const compact = JSON.stringify(report);
  const room = 8000 - issueDraft(report, compact).url.length;
  const exact = issueDraft(report, compact.replace("Example1,1", "Example1,1" + "x".repeat(room)));
  assert.equal(exact.url.length, 8000);
  assert.equal(exact.attachReport, false);

  // Pretty JSON that exceeds 8000 chars compacts to single-line JSON so the full report stays inline.
  const padded = JSON.stringify(report, null, 2) + " ".repeat(room + 50);
  const compacted = issueDraft(report, padded);
  assert.equal(compacted.attachReport, false);
  assert.ok(compacted.url.length <= 8000);
  const compactedBody = new URL(compacted.url).searchParams.get("body")!;
  assert.deepEqual(JSON.parse(compactedBody.split("\n```json\n")[1].split("\n```")[0]), report);

  // When even compact JSON exceeds 8000 chars, fall back to triage summary + saved file.
  const hugeGaps = Array.from({ length: 200 }, (_, i) => `mod${i}.dll!LongExportName_${i.toString().padStart(3, "0")}`);
  const huge = buildReport(base, { ...input, note: "A note to keep in the issue", apiGaps: { called: hugeGaps, imported: [] } });
  const oversized = issueDraft(huge, JSON.stringify(huge, null, 2));
  const body = new URL(oversized.url).searchParams.get("body")!;
  assert.equal(oversized.attachReport, true);
  assert.ok(oversized.url.length <= 8000);
  assert.ok(!body.includes("```json"));
  assert.ok(body.includes(huge.note!));
  assert.ok(body.includes(ISSUES.crash));
  assert.ok(body.includes("kind=api"));
  assert.ok(body.includes("exe+0x1234"));
  const unicode = buildReport(base, { ...input, note: "𠮷".repeat(2000) });
  const shortened = issueDraft(unicode, JSON.stringify(unicode, null, 2));
  assert.equal(shortened.attachReport, true);
  assert.ok(shortened.url.length <= 8000);
  const preview = new URL(shortened.url).searchParams.get("body")!;
  assert.ok(preview.includes("𠮷…"));
  assert.ok(!preview.includes("�"));
});

// spec: REPORT-FAIL-3, REPORT-SAVE-4
test("archive only guest crashes, including before the first frame", () => {
  const run = { jit: true, stop: "guest_exit" as const, processes: 1, exit_code: "0xc0000005", crash: "main" as const };
  const failure = { kind: "cpu" as const, after: "1m_10m" as const };
  assert.equal(gameCrashed({ run, failure }, false), true);
  assert.equal(gameCrashed({ run, failure }, true), false);
  assert.equal(gameCrashed({ run: { ...run, failed_is_child: true }, failure }, false), false);
  assert.equal(gameCrashed({ run: { ...run, failed_is_child: true, crash: "winedbg" }, failure }, false), true);
  for (const stop of ["user_close", "user_force_close", "host_error", "panic", "live_snapshot"] as const) {
    assert.equal(gameCrashed({ run: { ...run, stop }, failure }, false), false);
  }
  const exit = { jit: true, stop: "guest_exit" as const, processes: 1, exit_code: "0xffffffff" };
  assert.equal(gameCrashed({ run: exit, failure }, false), false);
  assert.equal(gameCrashed({ run: exit, failure: { ...failure, kind: "missing_dll" } }, false), false);
  assert.equal(gameCrashed({ run: null, failure: null }, false), false);
});

// spec: REPORT-DIAG-1, REPORT-ISSUE-1
test("only an explicit player choice reports a freeze, even after a missed snapshot deadline", () => {
  const hang = { exec_thread_responsive: false };
  const run = { jit: true, stop: "live_snapshot" as const, processes: 1 };
  const live = { run, timeline: null, failure: null, hang };
  assert.equal(manualSituation(live, true), "other");
  assert.equal(manualSituation({ ...live, run: null, hang: null }, true), "other");
  assert.equal(manualSituation({ ...live, run: { ...run, stop: "user_force_close" } }, false), "other");
  const report = buildReport(base, { ...input, ...live, situation: "freeze" });
  assert.deepEqual(report.issues, ["freeze"]);
  assert.deepEqual(report.hang, hang);
});
