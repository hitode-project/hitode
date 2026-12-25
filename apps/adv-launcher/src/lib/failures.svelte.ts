import { call } from "./bridge";
import { device } from "./device.svelte";
import type { RunSummary } from "./host";
import { buildReport, REPORT_SCHEMA, type Report } from "./report";
import { loadReportContext } from "./report-form.svelte";
import type { Game } from "./types";

const key = "adv-launcher.failures";
export interface CrashEntry {
  id: string;
  ended: number;
  report: Report;
}

function read(): CrashEntry[] {
  try {
    const entries: CrashEntry[] = JSON.parse(localStorage.getItem(key) ?? "[]");
    return entries.filter((entry) => entry.report.schema === REPORT_SCHEMA);
  } catch {
    return [];
  }
}

// Keep the exact, validated report across retries, updates and offline folders.
// The local game id and wall clock never enter the shared file.
export const failures = $state({
  entries: read(),
  pending: new Map<string, number>(),
  unavailable: new Set<string>(),
  stored: true,
});

function persist(entries: CrashEntry[]): boolean {
  try {
    localStorage.setItem(key, JSON.stringify(entries));
    return true;
  } catch {
    return false;
  }
}

export function deleteFailures(target: CrashEntry | "all"): boolean {
  // Match the selected crash, not a later one from the same game.
  const remaining = target === "all" ? [] : failures.entries.filter(
    (entry) => entry.id !== target.id || entry.ended !== target.ended,
  );
  if (!persist(remaining)) return false;
  failures.entries = remaining;
  failures.stored = true;
  return true;
}

export async function captureFailure(game: Game, summary: RunSummary) {
  const id = game.id;
  const ended = Date.now();
  failures.pending = new Map(failures.pending).set(id, ended);
  try {
    const ctx = await loadReportContext(game, summary, device.touch);
    const report = buildReport(ctx.base, {
      situation: ctx.timeline?.frames ? "crash" : "no_start",
      title: null, keepTitle: false, note: null, perfIssues: [],
      run: ctx.run, timeline: ctx.timeline, failure: ctx.failure,
      hang: ctx.hang, diagnostics: ctx.diagnostics, perf: ctx.perf, apiGaps: ctx.apiGaps,
    });
    const json = await call<string>("report_json", { report }, JSON.stringify(report));
    if (failures.pending.get(id) !== ended) return;
    failures.entries = [{ id, ended, report: JSON.parse(json) }, ...failures.entries.filter((entry) => entry.id !== id)];
    failures.unavailable.delete(id);
    failures.stored = persist(failures.entries);
  } catch {
    if (failures.pending.get(id) === ended) failures.unavailable.add(id);
  } finally {
    if (failures.pending.get(id) === ended) {
      const pending = new Map(failures.pending);
      pending.delete(id);
      failures.pending = pending;
    }
  }
}
