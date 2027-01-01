import type { CrashEntry } from "./failures.svelte";
import type { GameFinished, RunSummary } from "./host";
import type { RuntimeComponent } from "./redist";
import { gameCrashed } from "./report.ts";

type ExitSymptom = "no_start" | "crash";
export type LaunchRecovery = "native" | "permission" | "missing" | "access" | "registry"
  | "sync-error" | "save-tx" | "save-conflict" | RuntimeComponent;

/** Local presentation and repair instructions. Never add them to a report payload. */
export interface LaunchProblem {
  situation: ExitSymptom | "save";
  reason: string;
  summary: RunSummary | null;
  recovery?: LaunchRecovery;
  /** The program or script this run started instead of the game's main one. */
  exe?: string;
  archive?: Promise<CrashEntry | undefined>;
}

/** Only a confirmed runtime crash starts an archive capture. A symptom such
 * as "crash" can also describe an ambiguous exit and cannot open the form. */
export function problemRoute(gameId: string, problem: LaunchProblem) {
  return problem.archive
    ? { name: "report", gameId, problem } as const
    : { name: "recovery", gameId, problem } as const;
}

/** Preflight failures have no run. Never take evidence from the last session. */
export function startProblem(reason: string, recovery: LaunchRecovery, exe?: string): LaunchProblem {
  const save = recovery === "save-tx" || recovery === "sync-error" || recovery === "save-conflict";
  return { situation: save ? "save" : "no_start", reason, recovery, summary: null, ...(exe ? { exe } : {}) };
}

/** The shell exposes the low byte in exitCode and the full Windows status in the run. */
export function exitStatus(event: GameFinished): string | null {
  const status = event.summary.run?.exit_code;
  if (status && Number.isFinite(Number(status)) && Number(status) !== 0) return status;
  return "exitCode" in event && event.exitCode !== 0 ? String(event.exitCode) : null;
}

/** An abnormal exit can open the form without being a confirmed crash. */
export function exitProblem(
  event: GameFinished,
  stopped: boolean,
): { situation: ExitSymptom; archive: boolean } | null {
  const { run, timeline, failure } = event.summary;
  const stop = run?.stop;
  // A snapshot timeout is diagnostic only. Even a force close can be intentional.
  if (stopped || stop === "user_close" || stop === "user_force_close" || stop === "live_snapshot") return null;
  if ("error" in event && event.error === "cancelled") return null;
  const situation = timeline?.frames ? "crash" : "no_start";
  if (gameCrashed(event.summary, false)) return { situation, archive: true };
  const abnormal = "error" in event || exitStatus(event) !== null
    || stop === "guest_failure" || stop === "host_error" || stop === "panic"
    || (failure && !run?.failed_is_child);
  return abnormal || timeline?.frames === 0 ? { situation, archive: false } : null;
}
