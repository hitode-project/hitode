import assert from "node:assert/strict";
import test from "node:test";
import type { GameFinished, RunSummary } from "./host";
import { exitProblem, exitStatus, problemRoute, startProblem } from "./launch-problem.ts";

const run = { jit: true, processes: 1, stop: "guest_exit" as const };
const timeline = { frames: 120, last_frame: 9900, end: 10000 };
const failure = { kind: "cpu" as const, after: "lt_1m" as const };
const base: RunSummary = { run, timeline, failure: null, perf: null };
function exit(summary: Partial<RunSummary> = {}, exitCode = 0): GameFinished {
  return { gameId: "g1", summary: { ...base, ...summary }, exitCode };
}

// spec: REPORT-SAVE-4
test("normal exits, explicit stops and cancelled launches do not solicit feedback", () => {
  assert.equal(exitProblem(exit(), false), null);
  assert.equal(exitProblem(exit({ timeline: null, run: null }), false), null);
  assert.equal(exitProblem(exit({ failure, run: { ...run, failed_is_child: true } }), false), null);
  assert.equal(exitProblem(exit({ failure }, 1), true), null);
  assert.equal(exitProblem({ gameId: "g1", summary: base, error: "cancelled" }, false), null);
  for (const stop of ["user_close", "user_force_close", "live_snapshot"] as const) {
    const event = exit({ run: { ...run, stop }, hang: { exec_thread_responsive: true } }, 1);
    assert.equal(exitProblem(event, false), null);
  }
});

// spec: REPORT-SAVE-4, REPORT-TIME-1
test("static dialogue, menus and a slow first frame never imply a freeze on force close", () => {
  const closed = { ...run, stop: "user_force_close" as const };
  for (const hang of [undefined, null, { exec_thread_responsive: true }]) {
    for (const end of [5000, 60000, 3600000]) {
      for (const frames of [{ frames: 0 }, { frames: 1 }, { frames: 120, last_frame: 0 }]) {
        const event = exit({ run: closed, timeline: { ...frames, end }, hang });
        assert.equal(exitProblem(event, true), null);
        assert.equal(exitProblem(event, false), null);
      }
    }
  }
});

// spec: REPORT-SAVE-4, REPORT-DIAG-1
test("a snapshot timeout alone never solicits feedback or masks a real failure", () => {
  const hang = { exec_thread_responsive: false };
  for (const stop of ["user_force_close", "user_close", "live_snapshot", "guest_exit"] as const) {
    assert.equal(exitProblem(exit({ run: { ...run, stop }, hang }), false), null);
  }
  assert.equal(exitProblem(exit({ run: { ...run, stop: "user_force_close" }, hang }, 1), true), null);
  assert.deepEqual(exitProblem(exit({ hang, failure }), false), { situation: "crash", archive: false });
  assert.deepEqual(exitProblem(exit({ hang, failure, run: { ...run, crash: "main" } }), false), { situation: "crash", archive: true });
});

// spec: REPORT-SAVE-4, REPORT-FAIL-3
test("failures and nonzero status retain a symptom without creating a crash archive", () => {
  const crash = { situation: "crash", archive: false };
  const noStart = { situation: "no_start", archive: false };
  assert.deepEqual(exitProblem(exit({}, 1), false), crash);
  assert.equal(exitStatus(exit({ run: { ...run, exit_code: "0x0" } }, 42)), "42");
  assert.equal(exitStatus(exit({ run: { ...run, exit_code: "0xc0000005" } }, 5)), "0xc0000005");
  assert.deepEqual(exitProblem(exit({ run: { ...run, exit_code: "0x100" } }), false), crash);
  assert.deepEqual(exitProblem(exit({ timeline: { frames: 0, end: 1 } }), false), noStart);
  assert.deepEqual(exitProblem({ gameId: "g1", summary: { ...base, timeline: null }, error: "missing_dll:mfc140.dll" }, false), noStart);
  for (const stop of ["guest_failure", "host_error", "panic"] as const) {
    assert.deepEqual(exitProblem(exit({ run: { ...run, stop } }), false), crash);
  }
  for (const crash of ["main", "winedbg"] as const) {
    const summary = { run: { ...run, crash }, failure };
    assert.deepEqual(exitProblem(exit(summary), false), { situation: "crash", archive: true });
    assert.deepEqual(exitProblem(exit({ ...summary, timeline: null }), false), { situation: "no_start", archive: true });
  }
});

// spec: REPORT-SAVE-4
test("a rejected start retains the repair choice without reusing a previous run", () => {
  for (const recovery of ["permission", "access", "missing", "registry", { id: "wine-x64", name: "Wine x86_64" }, { id: "vc140-mfc", name: "MFC", dll: "mfc140.dll" }] as const) {
    assert.deepEqual(startProblem("local", recovery), { reason: "local", recovery, summary: null, situation: "no_start" });
  }
  // Repairing another program of the game starts that one again.
  assert.equal(startProblem("local", { id: "wine-mono", name: "Wine Mono" }, "tool.exe").exe, "tool.exe");
  for (const recovery of ["save-tx", "save-conflict", "sync-error"] as const) {
    assert.deepEqual(startProblem("local", recovery), { reason: "local", recovery, summary: null, situation: "save" });
  }
});

// spec: REPORT-SAVE-4
test("only an exit with a confirmed crash capture opens feedback automatically", () => {
  for (const repair of ["permission", "missing", "access", "registry", "sync-error", "save-tx", "save-conflict"] as const) {
    assert.equal(problemRoute("g1", startProblem("local", repair)).name, "recovery");
  }
  for (const event of [
    exit({}, 42),
    exit({ timeline: { frames: 0, end: 1 } }),
    exit({ failure, run: { ...run, stop: "host_error" } }),
    { gameId: "g1", summary: base, error: "missing_dll:mfc140u.dll" },
  ]) {
    const issue = exitProblem(event, false);
    assert.ok(issue && !issue.archive);
    const problem = { situation: issue.situation, summary: event.summary, reason: "local" };
    assert.equal(problemRoute(event.gameId, problem).name, "recovery");
  }
  for (const crash of ["main", "winedbg"] as const) {
    const event = exit({ run: { ...run, crash }, failure });
    const issue = exitProblem(event, false);
    assert.ok(issue?.archive);
    const archive = Promise.resolve(undefined);
    const problem = { situation: issue.situation, summary: event.summary, reason: "local", archive };
    assert.equal(problemRoute(event.gameId, problem).name, "report");
  }
});
