import type { CrashEntry } from "./failures.svelte";
import type { GameFinished, RunSummary } from "./host";
import type { RuntimeComponent } from "./redist";
import { gameCrashed } from "./report.ts";

type ExitSymptom = "no_start" | "freeze" | "crash";
export type LaunchRecovery = "permission" | "missing" | "access" | "registry"
  | "sync-error" | "save-tx" | "save-conflict" | RuntimeComponent;

/** Local presentation and repair instructions. Never add them to a report payload. */
export interface LaunchProblem {
  situation: ExitSymptom | "save";
  reason: string;
  summary: RunSummary | null;
  recovery?: LaunchRecovery;
  archive?: Promise<CrashEntry | undefined>;
}

/** Preflight failures have no run. Never take evidence from the last session. */
export function startProblem(reason: string, recovery: LaunchRecovery): LaunchProblem {
  const save = recovery === "save-tx" || recovery === "sync-error" || recovery === "save-conflict";
  return { situation: save ? "save" : "no_start", reason, recovery, summary: null };
}

/** The shell exposes the low byte in exitCode and the full Windows status in the run. */
export function exitStatus(event: GameFinished): string | null {
  const status = event.summary.run?.exit_code;
  if (status && Number.isFinite(Number(status)) && Number(status) !== 0) return status;
  return "exitCode" in event && event.exitCode !== 0 ? String(event.exitCode) : null;
}

/** Waiting for input can leave a responsive game on the same frame indefinitely.
 * A force close always collects a snapshot, even when nothing was wrong. */
export function forceCloseSymptom(hang: RunSummary["hang"]): "freeze" | "other" {
  return hang?.exec_thread_responsive === false ? "freeze" : "other";
}

/** An abnormal exit can open the form without being a confirmed crash. */
export function exitProblem(
  event: GameFinished,
  stopped: boolean,
): { situation: ExitSymptom; archive: boolean } | null {
  const { run, timeline, failure, hang } = event.summary;
  const stop = run?.stop;
  if (stop === "user_close" || stop === "live_snapshot") return null;
  if ("error" in event && event.error === "cancelled") return null;
  if (stop === "user_force_close") {
    const situation = forceCloseSymptom(hang);
    return situation === "freeze" ? { situation, archive: false } : null;
  }
  if (stopped) return null;
  const situation = timeline?.frames ? "crash" : "no_start";
  if (gameCrashed(event.summary, false)) return { situation, archive: true };
  if (hang?.exec_thread_responsive === false) return { situation: "freeze", archive: false };
  const abnormal = "error" in event || exitStatus(event) !== null
    || stop === "guest_failure" || stop === "host_error" || stop === "panic"
    || (failure && !run?.failed_is_child);
  return abnormal || timeline?.frames === 0 ? { situation, archive: false } : null;
}
