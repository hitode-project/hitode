export const CLOUD_PROBE_COOLDOWN_MS = 5 * 60 * 1000;
/** Re-arm after each idle transition, retaining the cooldown across foreground visits. */
export function cloudPrefetchDelay(
  state: { supported: boolean; enabled: boolean; health: CloudHealthStatus; visible: boolean; playing: boolean },
  elapsedMs: number,
): number | null {
  if (!state.supported || !state.enabled || state.health === "paused" || !state.visible || state.playing) return null;
  return Math.max(15_000, 5 * 60_000 - elapsedMs);
}

/** A new read or an explicit user action supersedes any outstanding response. */
export class RequestSequence {
  #sequence = 0;

  invalidate() {
    this.#sequence++;
  }

  begin() {
    const request = ++this.#sequence;
    return () => request === this.#sequence;
  }
}

export const LAN_HEARTBEAT_INTERVAL_MS = 50 * 1000;
export const UPLOAD_TOAST_DELAY_MS = 400;
export const UPLOAD_SUCCESS_TOAST_MS = 1800;

export const CLOUD_RETRY_BACKOFF_MS = [
  30 * 1000,
  2 * 60 * 1000,
  5 * 60 * 1000,
  15 * 60 * 1000,
] as const;

export type CloudHealthStatus =
  | "unknown"
  | "checking"
  | "paused"
  | "disabled"
  | "degraded"
  | "connected"
  | "offline"
  | "auth_error";

export type PendingCloudReason = "offline" | "auth" | "conflict" | "error";

export type PendingCloudEntry = {
  gameId: string;
  destinationId?: string;
  generation?: number;
  updatedAt: number;
  reason: PendingCloudReason;
  lastError: string | null;
};

export type RepositoryProbe = {
  id: string | null;
  status: "paused" | "connected" | "offline" | "auth_error";
  checkedAt: number;
  error: string | null;
};

/** Prefer a confirmed connection, then an untested destination over a known failure. */
export function browseDefault<T extends { id: string | null; error?: string | null; status: { enabled: boolean; paused: boolean } }>(
  rows: T[], probes: RepositoryProbe[],
) {
  const active = rows.filter(row => row.status.enabled && !row.status.paused);
  const probe = (row: T) => probes.find(p => p.id === row.id);
  return active.find(row => !row.error && probe(row)?.status === "connected")
    ?? active.find(row => !row.error && !probe(row)) ?? active.find(row => !row.error) ?? active[0];
}

export function aggregateHealth(rows: RepositoryProbe[], count: number): CloudHealthStatus {
  if (rows.some((r) => r.status === "auth_error")) return "auth_error";
  if (rows.length !== count || !count) return "unknown";
  const active = rows.filter(r => r.status !== "paused");
  if (!active.length) return "paused";
  const connected = active.filter((r) => r.status === "connected").length;
  return connected === active.length ? "connected" : connected ? "degraded" : "offline";
}

export type CloudProbeView = {
  repositories?: RepositoryProbe[];
  status: "disabled" | "degraded" | RepositoryProbe["status"];
  checkedAt: number;
  error: string | null;
};

export type CloudSyncEvent = {
  gameId: string;
  gameTitle: string;
  phase: "started" | "succeeded" | "failed" | "conflict";
  reason: string | null;
  error: string | null;
};

export type CloudRetrySummary = {
  attempted: number;
  synced: number;
  remaining: PendingCloudEntry[];
  health: CloudProbeView;
};

export type LanPeerPresenceView = {
  hubAvailable?: boolean;
  offered?: boolean;
  cloudOffer?: boolean;
  deviceId: string;
  online: boolean;
  lastSeenAt: number | null;
  addr: string | null;
};

export type LanProbeResult = {
  peers: LanPeerPresenceView[];
  pulledGames: number;
  pushedGames: number;
  pendingGames: number;
};

export type CloudSyncToast = {
  kind: "uploading" | "succeeded" | "failed" | "conflict";
  gameId: string;
  gameTitle: string;
  reason: string | null;
  error: string | null;
};

export type AttentionDotTone = "none" | "warn" | "danger";

export function shouldProbeCloud(
  enabled: boolean,
  checkedAt: number | null,
  now: number,
  force = false,
): boolean {
  if (!enabled) return false;
  if (force || checkedAt === null) return true;
  if (now < checkedAt) return true;
  return now - checkedAt >= CLOUD_PROBE_COOLDOWN_MS;
}

/**
 * Restrained attention dot rule shared across home screen, Settings, and per-game UI:
 * - No dot in normal operation or when offline with nothing unsynced.
 * - Red ("danger") when credentials/passphrase fail OR a save conflict needs resolution.
 * - Amber ("warn") when local saves are waiting in the cloud upload outbox.
 */
export function cloudAttentionTone(
  enabled: boolean,
  health: CloudHealthStatus,
  pending: readonly PendingCloudEntry[],
): AttentionDotTone {
  if (!enabled || health === "paused") return "none";
  if (
    health === "auth_error" ||
    pending.some((entry) => entry.reason === "auth" || entry.reason === "conflict")
  ) {
    return "danger";
  }
  if (pending.length > 0 || health === "degraded") return "warn";
  return "none";
}

export function classifyCloudErrorText(err: string): "auth" | "offline" | "error" {
  const lower = err.toLowerCase();
  if (
    lower.includes("401") ||
    lower.includes("403") ||
    lower.includes("unauthorized") ||
    lower.includes("forbidden") ||
    lower.includes("authentication") ||
    lower.includes("credentials") ||
    lower.includes("credential") ||
    lower.includes("password") ||
    lower.includes("passphrase") ||
    lower.includes("repository id") || lower.includes("pinned remote repository") ||
    lower.includes("key mismatch") ||
    lower.includes("invalidaccesskeyid") ||
    lower.includes("signaturedoesnotmatch") ||
    lower.includes("accessdenied") ||
    lower.includes("repo identity mismatch") ||
    lower.includes("repository id mismatch") ||
    lower.includes("decrypt")
  ) {
    return "auth";
  }
  if (
    lower.includes("timed out") ||
    lower.includes("timeout") ||
    lower.includes("dns") ||
    lower.includes("connect") ||
    lower.includes("network") ||
    lower.includes("unreachable") ||
    lower.includes("offline") ||
    lower.includes("connection refused") ||
    lower.includes("connection reset") ||
    lower.includes("broken pipe") ||
    lower.includes("502") ||
    lower.includes("503") ||
    lower.includes("504")
  ) {
    return "offline";
  }
  return "error";
}

export function hasRetryablePending(
  pending: readonly PendingCloudEntry[],
  includeAuth = false,
): boolean {
  return pending.some(
    (entry) => entry.reason !== "conflict" && (includeAuth || entry.reason !== "auth"),
  );
}

const BENIGN_SKIP_REASONS = new Set([
  "deleted locally",
  "temporary save set active; skipped until reverted",
  "temporary session progress; skipped from auto-push",
  "cannot delete active or last save set via remote tombstone",
  "local set has locked backups; kept despite remote tombstone",
]);

/**
 * Mirrors Rust `GameSyncReport::disposition() == Confirmed`: returns true only
 * when the work key resolved and no set failed, conflicted, or hit compat mismatch.
 */
export function isCloudReportConfirmed(report: {
  workKey: string | null;
  outcomes: readonly { action: string; reason?: string }[];
}): boolean {
  if (!report.workKey) return false;
  for (const outcome of report.outcomes) {
    if (outcome.action === "conflict" || outcome.action === "compatForkRequired") {
      return false;
    }
    if (outcome.action === "skipped" && !BENIGN_SKIP_REASONS.has(outcome.reason ?? "")) {
      return false;
    }
  }
  return true;
}

// spec: HOST-SAVE-22
export function choiceDelivered(
  gameId: string,
  report: Parameters<typeof isCloudReportConfirmed>[0] | undefined,
  pending: readonly Pick<PendingCloudEntry, "gameId">[],
): boolean {
  return !!report && isCloudReportConfirmed(report) && !pending.some(e => e.gameId === gameId);
}

/**
 * Computes bounded exponential backoff with ±15% jitter for foreground pending retries.
 */
export function nextRetryBackoffMs(attempt: number, randomUnit = Math.random()): number {
  const idx = Math.max(0, Math.min(attempt, CLOUD_RETRY_BACKOFF_MS.length - 1));
  const base = CLOUD_RETRY_BACKOFF_MS[idx]!;
  const jitter = 0.85 + Math.max(0, Math.min(1, randomUnit)) * 0.3;
  return Math.round(base * jitter);
}
