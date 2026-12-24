export const CLOUD_PROBE_COOLDOWN_MS = 5 * 60 * 1000;
export const LAN_HEARTBEAT_INTERVAL_MS = 50 * 1000;
export const UPLOAD_TOAST_DELAY_MS = 400;
export const UPLOAD_SUCCESS_TOAST_MS = 1800;

export type CloudHealthStatus =
  | "unknown"
  | "checking"
  | "disabled"
  | "connected"
  | "offline"
  | "auth_error";

export type PendingCloudReason = "offline" | "auth" | "conflict" | "error";

export type PendingCloudEntry = {
  gameId: string;
  updatedAt: number;
  reason: PendingCloudReason;
  lastError: string | null;
};

export type CloudProbeView = {
  status: "disabled" | "connected" | "offline" | "auth_error";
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
  return now - checkedAt >= CLOUD_PROBE_COOLDOWN_MS;
}

/**
 * Restrained attention dot rule for the home screen / Settings button:
 * - No dot in normal operation or when offline with nothing unsynced.
 * - Red ("danger") when credentials/passphrase need attention.
 * - Amber ("warn") when local saves are waiting in the cloud upload outbox.
 */
export function cloudAttentionTone(
  enabled: boolean,
  health: CloudHealthStatus,
  pending: readonly PendingCloudEntry[],
): AttentionDotTone {
  if (!enabled) return "none";
  if (health === "auth_error" || pending.some((entry) => entry.reason === "auth")) {
    return "danger";
  }
  if (pending.length > 0) return "warn";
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
    lower.includes("passphrase") ||
    lower.includes("key mismatch") ||
    lower.includes("invalidaccesskeyid") ||
    lower.includes("signaturedoesnotmatch") ||
    lower.includes("accessdenied") ||
    lower.includes("repo identity mismatch")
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
