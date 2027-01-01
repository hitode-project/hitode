import { isCloudReportConfirmed } from "./save-sync-health.ts";
import type {
  CompatMismatch, ConflictResolution, GameSyncInfoView, GameSyncReport, LanSyncSummary, SyncConflict, SyncSource,
} from "./save-sync.svelte";

/** Extracts the first conflict from a sync report, if any. */
function firstSyncConflict(report: GameSyncReport): SyncConflict | null {
  for (const outcome of report.outcomes) {
    if (outcome.action === "conflict") {
      const { action: _action, ...rest } = outcome;
      return rest;
    }
  }
  return null;
}

/** Extracts the first executable compatibility mismatch from a sync report, if any. */
function firstCompatMismatch(report: GameSyncReport): CompatMismatch | null {
  for (const outcome of report.outcomes) {
    if (outcome.action === "compatForkRequired") {
      const { action: _action, ...rest } = outcome;
      return rest;
    }
  }
  return null;
}

type SyncPass = {
  lan?: LanSyncSummary;
  cloud?: GameSyncReport;
  lanError?: string;
  cloudError?: string;
  setup?: string;
  choice?: { source: SyncSource; conflict: SyncConflict | null; compat: CompatMismatch | null };
};

function needsSetup(reason: unknown) {
  return /save_location_unavailable|save_variant_mismatch/.test(String(reason));
}

function setupError(report: GameSyncReport): string | undefined {
  for (const outcome of report.outcomes) {
    if (outcome.action === "skipped" && needsSetup(outcome.reason)) return outcome.reason;
  }
}

/** Collect LAN heads first. A repository pass can then resolve all known
 * branches together, even when a different repository is offline. */
export async function collectSaveSources(
  info: GameSyncInfoView, quick: boolean, active: () => boolean,
  lan: () => Promise<LanSyncSummary>, cloud: () => Promise<GameSyncReport>,
): Promise<SyncPass> {
  const result: SyncPass = {};
  let pending: SyncConflict | null = null;
  if (info.lanEnabled && (info.hasPendingInbox || info.pairedPeerCount > 0)) {
    try {
      result.lan = await lan();
      if (!active()) return result;
      const setup = setupError(result.lan.report);
      if (setup) return { ...result, setup };
      pending = firstSyncConflict(result.lan.report);
      const compat = firstCompatMismatch(result.lan.report);
      if (!pending && compat) {
        result.choice = { source: "lan", conflict: null, compat };
        return result;
      }
    } catch (e) {
      if (!active()) return result;
      if (needsSetup(e)) return { setup: String(e) };
      result.lanError = String(e);
    }
  }
  if (info.cloudEnabled && (!quick || info.cloudAutoSyncOnLaunch)) {
    try {
      const report = await cloud();
      if (!active()) return result;
      result.cloud = report;
      const setup = setupError(report);
      if (setup) return { ...result, setup };
      const conflict = firstSyncConflict(report);
      const compat = conflict ? null : firstCompatMismatch(report);
      if (conflict || compat) {
        result.choice = { source: "cloud", conflict, compat };
        return result;
      }
      if (isCloudReportConfirmed(report)) {
        if (!result.lan?.incompleteConflict && pending?.workKey === report.workKey) pending = null;
      }
    } catch (e) {
      if (!active()) return result;
      if (needsSetup(e)) return { setup: String(e) };
      result.cloudError = String(e);
    }
  }
  if (pending) result.choice = { source: "lan", conflict: pending, compat: null };
  return result;
}

export type LaunchSaveHint = {
  /** null means local. An empty string is a remote save without a display name. */
  source: string | null;
  /** True only when this launch pass itself pulled or chose the remote save. */
  fresh: boolean;
};

export function launchSaveHint(
  skip: boolean, info: Pick<GameSyncInfoView, "syncedIn" | "fromDeviceName">,
  pass: SyncPass, setId?: string, resolved: string | null = null,
): LaunchSaveHint {
  if (skip) return { source: null, fresh: false };
  for (const report of [pass.cloud, pass.lan?.report]) {
    for (const item of report?.outcomes ?? []) {
      if (item.action !== "pulled" && item.action !== "createdLocalSet") continue;
      if (setId && setId !== item.localSetId) continue;
      if (item.action === "pulled" && !item.materialized) continue;
      return { source: item.fromDeviceName.trim(), fresh: true };
    }
  }
  if (resolved !== null) return { source: resolved, fresh: true };
  return info.syncedIn
    ? { source: info.fromDeviceName?.trim() ?? "", fresh: false }
    : { source: null, fresh: false };
}

// null means local. An empty string is a remote save without a display name.
export function launchSaveSource(
  skip: boolean, info: Pick<GameSyncInfoView, "syncedIn" | "fromDeviceName">,
  pass: SyncPass, setId?: string, resolved: string | null = null,
): string | null {
  return launchSaveHint(skip, info, pass, setId, resolved).source;
}

export function remoteChoice(conflict: SyncConflict, resolution: ConflictResolution): string | null {
  if (resolution.choice === "keepLocal" ||
    (resolution.choice === "keepBoth" && resolution.launchSide === "local")) return null;
  const rev = resolution.choice === "keepAllRemote" ? resolution.launchRevId
    : resolution.choice === "keepBoth" ? resolution.remoteRevId : resolution.revId;
  return conflict.remoteBranches.find(branch => !rev || branch.revId === rev)?.deviceName.trim() ?? "";
}
