import assert from "node:assert/strict";
import test from "node:test";
import type { GameFinished, RunSummary } from "./host";
import { exitProblem, exitStatus, startProblem } from "./launch-problem.ts";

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
test("force close needs evidence of a stall and never archives a crash", () => {
  const closed = { ...run, stop: "user_force_close" as const };
  const summary = { run: closed, hang: { exec_thread_responsive: true } };
  const freeze = { situation: "freeze", archive: false };
  assert.equal(exitProblem(exit(summary), true), null);
  assert.equal(exitProblem(exit({ ...summary, timeline: { frames: 1, end: 9000 } }), true), null);
  assert.equal(exitProblem(exit({ ...summary, timeline: { ...timeline, last_frame: 5001 } }), true), null);
  assert.deepEqual(exitProblem(exit({ ...summary, timeline: { ...timeline, last_frame: 5000 } }), true), freeze);
  assert.deepEqual(exitProblem(exit({ ...summary, timeline: { frames: 0, end: 5000 } }), true), freeze);
  assert.deepEqual(exitProblem(exit({ run: closed, hang: { exec_thread_responsive: false } }), true), freeze);
});

// spec: REPORT-SAVE-4, REPORT-FAIL-3
test("failures and nonzero status open an editable draft without creating a crash archive", () => {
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
  for (const recovery of ["permission", "access", "missing", "registry", { id: "vc140-mfc", name: "MFC", dll: "mfc140.dll" }] as const) {
    assert.deepEqual(startProblem("local", recovery), { reason: "local", recovery, summary: null, situation: "no_start" });
  }
  for (const recovery of ["save-tx", "save-conflict", "sync-error"] as const) {
    assert.deepEqual(startProblem("local", recovery), { reason: "local", recovery, summary: null, situation: "save" });
  }
});
