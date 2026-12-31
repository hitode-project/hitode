import { displayWinPath } from "./display-path";
import type { Prefs } from "./prefs.svelte";
import type { GameValues } from "./fake-settings";
import type { Codepage } from "./host";
import { device } from "./device.svelte";
import { pairedComputers } from "./sharing";
import { collectSaveSources } from "./save-sync-pass";
import { call as callHost, inTauri, onHostEvent } from "./bridge";
import { library } from "./library.svelte";
import { repositoryDraft, sameCloudBackendIdentity, type CloudBackendConfig, type RepositoryKind } from "./repository";
import { mergeSubtitleSync, prepareSubtitleSync } from "./fake-settings";
import type { SharedSubtitles } from "./subtitle-sync";
import { t } from "./i18n.svelte";
import type { ExportOutcome, LaunchFingerprint } from "./saves.svelte";
import {
  aggregateHealth,
  RequestSequence,
  cloudPrefetchDelay,
  type RepositoryProbe,
  classifyCloudErrorText,
  cloudAttentionTone,
  choiceDelivered,
  hasRetryablePending,
  isCloudReportConfirmed,
  LAN_HEARTBEAT_INTERVAL_MS,
  nextRetryBackoffMs,
  shouldProbeCloud,
  UPLOAD_SUCCESS_TOAST_MS,
  UPLOAD_TOAST_DELAY_MS,
  type AttentionDotTone,
  type CloudHealthStatus,
  type CloudProbeView,
  type CloudRetrySummary,
  type CloudSyncEvent,
  type CloudSyncToast,
  type LanPeerPresenceView,
  type LanProbeResult,
  type PendingCloudEntry,
  type PendingCloudReason,
} from "./save-sync-health";

export { hasRetryablePending, isCloudReportConfirmed, sameCloudBackendIdentity, type CloudBackendConfig };

async function call<T>(command: string, args: Record<string, unknown>, fallback: T): Promise<T> {
  try {
    return await callHost(command, args, fallback);
  } catch (error) {
    if (error === "sync-state") throw t("无法读取同步设置。");
    throw error;
  }
}

export type {
  AttentionDotTone,
  CloudHealthStatus,
  CloudProbeView,
  CloudRetrySummary,
  CloudSyncEvent,
  CloudSyncToast,
  LanPeerPresenceView,
  LanProbeResult,
  PendingCloudEntry,
  PendingCloudReason,
};

export type TrustedPeer = {
  deviceId: string;
  deviceName: string;
  platform: string;
  pubkeyB64: string;
  mldsaPubkeyB64: string;
  fingerprint: string;
  lastAddr: string | null;
  pairedAt: number;
  lastSeenAt: number | null;
};

export type PairingSessionView = {
  code: string;
  port: number;
  addresses: string[];
  fingerprint: string;
  uri: string | null;
  expiresAt: number;
};

export type LanStatusView = {
  deviceId: string;
  deviceName: string;
  platform: string;
  fingerprint: string;
  enabled: boolean;
  listening: boolean;
  port: number | null;
  addresses: string[];
  peers: TrustedPeer[];
  hubPeers: string[];
  pairing: PairingSessionView | null;
};

export type DiscoveredPeer = {
  deviceId: string;
  deviceName: string;
  platform: string;
  fingerprint: string;
  addr: string;
  paired: boolean;
};

export type GameSyncInfoView = {
  syncedIn?: boolean;
  fromDeviceName?: string | null;
  gameId: string;
  workKey: string | null;
  workKeyOverride: string | null;
  lanEnabled: boolean;
  pairedPeerCount: number;
  hasPendingInbox: boolean;
  cloudEnabled: boolean;
  cloudBackendKind: "none" | "webdav" | "s3" | "hub" | "directory" | "smb";
  cloudAutoSyncOnLaunch: boolean;
};

export type CloudStatusView = {
  error?: string | null;
  paused: boolean;
  enabled: boolean;
  backend: CloudBackendConfig;
  encrypt: boolean;
  autoSyncOnLaunch: boolean;
  autoSyncOnExit: boolean;
  hasPassword: boolean;
  hasSecretKey: boolean;
  hasPassphrase: boolean;
  plaintextCredentials?: boolean;
  knownRepoId: string | null;
  lastSyncedAt: number | null;
};

export type CloudConfigureInput = {
  enabled: boolean;
  backend: CloudBackendConfig;
  encrypt: boolean;
  autoSyncOnLaunch: boolean;
  autoSyncOnExit: boolean;
  webdavPassword?: string | null;
  s3SecretAccessKey?: string | null;
  passphrase?: string | null;
  reusePassphraseFrom?: string | null;
  clearPassphrase?: boolean;
};

export type CloudTestResult = {
  ok: boolean;
  repoExisted: boolean;
  repoEncrypted: boolean;
  deviceCount: number;
};

export type CloudBatchSyncReport = {
  attempted: number;
  uploaded: number;
  pulled: number;
  upToDate: number;
  conflicts: number;
  failed: number;
  remaining: PendingCloudEntry[];
  health: CloudProbeView;
};

export type SyncSource = "lan" | "cloud";

export type ConflictKind = "localVsRemote" | "remoteDivergence";
export type ConflictSide = "local" | "remote";

export type ConflictLocalBranch = {
  fileCount?: number;
  totalBytes?: number;
  revId: string;
  updatedAt: number;
  contentDigest: string;
};

export type ConflictRemoteBranch = {
  fileCount?: number;
  totalBytes?: number;
  revId: string;
  deviceId: string;
  deviceName: string;
  updatedAt: number;
  contentDigest: string;
  compat?: LaunchFingerprint | null;
};

export type SyncConflict = {
  kind: ConflictKind;
  workKey: string;
  gameId: string;
  localSetId?: string | null;
  syncSetId: string;
  setName: string;
  local?: ConflictLocalBranch | null;
  expectedLocalHeadRev?: string | null;
  remoteBranches: ConflictRemoteBranch[];
  observedHeads?: string;
  commonAncestorRev?: string | null;
};

export type ConflictResolution =
  | { choice: "keepLocal" }
  | { choice: "useRemote"; revId?: string | null }
  | {
      choice: "keepBoth";
      launchSide: ConflictSide;
      remoteRevId?: string | null;
      forkSetName?: string | null;
    }
  | {
      choice: "keepAllRemote";
      launchRevId: string;
      forkSetNames?: Record<string, string>;
    };

export type ConflictResolutionResult = {
  mergedRevId: string;
  activeSetId: string;
  forkSetIds?: string[];
};

export type CompatMismatch = {
  isActive: boolean;
  workKey: string;
  gameId: string;
  localSetId: string;
  syncSetId: string;
  remoteRevId: string;
  remoteDigest?: string;
  remoteDeviceName: string;
  remoteDeviceId?: string;
  localCompat?: LaunchFingerprint | null;
  remoteCompat?: LaunchFingerprint | null;
  expectedLocalHeadRev?: string | null;
};

export type CompatResolution =
  | { choice: "forkRemote"; forkSetName?: string | null }
  | { choice: "acceptIntoSet" };

export type SetSyncOutcome =
  | { action: "upToDate"; syncSetId: string; revId: string | null }
  | { action: "pushed"; syncSetId: string; revId: string; blobsUploaded: number }
  | {
      action: "pulled";
      syncSetId: string;
      localSetId: string;
      revId: string;
      fromDeviceName: string;
      blobsDownloaded: number;
      materialized: boolean;
    }
  | {
      action: "createdLocalSet";
      syncSetId: string;
      localSetId: string;
      setName: string;
      revId: string;
      fromDeviceName: string;
      blobsDownloaded: number;
    }
  | { action: "deletedLocalSet"; syncSetId: string; localSetId: string }
  | ({ action: "compatForkRequired" } & CompatMismatch)
  | ({ action: "conflict" } & SyncConflict)
  | { action: "skipped"; syncSetId: string; reason: string };

export type GameSyncReport = {
  subtitles?: SharedSubtitles[];
  gameId: string;
  workKey: string | null;
  outcomes: SetSyncOutcome[];
  headPublished: boolean;
};

export type LanSyncSummary = {
  report: GameSyncReport;
  syncedPeers: string[];
  unreachablePeers: string[];
  appliedFromInbox: boolean;
  incompleteConflict?: boolean;
};

export async function syncGameSources(
  gameId: string, info: GameSyncInfoView, quick: boolean, active: () => boolean,
) {
  const pass = await collectSaveSources(info, quick, active,
    () => syncGameLan(gameId, quick), () => syncGameCloud(gameId, quick));
  if (active()) {
    if (pass.cloudError) cloudSync.markError(pass.cloudError);
    else if (pass.cloud) {
      if (!pass.choice && isCloudReportConfirmed(pass.cloud)) cloudSync.markSynced(gameId);
      else void cloudSync.refreshPending();
    }
  }
  return pass;
}

export function formatPlatform(platform: string): string {
  switch (platform) {
    case "macos":
      return "macOS";
    case "ios":
      return "iOS";
    case "android":
      return "Android";
    case "windows":
      return "Windows";
    case "linux":
      return "Linux";
    default:
      return platform;
  }
}

// ---------------------------------------------------------------------------
// Stateful browser preview mocks (for `!inTauri` development & UI verification)
// ---------------------------------------------------------------------------

let mockStatus: LanStatusView = {
  deviceId: "dev_preview_mac",
  deviceName: "MacBook Pro",
  platform: "macos",
  fingerprint: "7f4a2c91",
  enabled: true,
  listening: true,
  port: 54821,
  addresses: ["192.168.1.12:54821"],
  hubPeers: [],
  peers: [
    {
      deviceId: "dev_preview_ios",
      deviceName: "iPhone 16 Pro",
      platform: "ios",
      pubkeyB64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
      mldsaPubkeyB64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
      fingerprint: "3b9e10f4",
      lastAddr: "192.168.1.24:53104",
      pairedAt: Date.now() - 86_400_000 * 3,
      lastSeenAt: Date.now() - 180_000,
    },
  ],
  pairing: null,
};

let mockWorkKeyOverrides: Record<string, string> = {};
const previewWorkKey = (gameId: string) => mockWorkKeyOverrides[gameId] ?? "preview:" + gameId;
let mockSyncCount = 0;
let mockCloudStatus: CloudStatusView = {
  paused: false,
  enabled: false,
  backend: { kind: "none" },
  encrypt: true,
  autoSyncOnLaunch: true,
  autoSyncOnExit: true,
  hasPassword: false,
  hasSecretKey: false,
  hasPassphrase: false,
  knownRepoId: null,
  lastSyncedAt: null,
};
let mockCloudSecrets = {
  webdavPassword: "",
  s3SecretAccessKey: "",
  passphrase: "",
};
let mockPendingCloud: PendingCloudEntry[] = [];

const MOCK_CROCKFORD = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";

function mockGeneratePassphrase(): string {
  const bytes = new Uint8Array(15);
  crypto.getRandomValues(bytes);
  let out = "";
  let bitBuf = 0;
  let bits = 0;
  let emitted = 0;
  for (const b of bytes) {
    bitBuf = (bitBuf << 8) | b;
    bits += 8;
    while (bits >= 5) {
      bits -= 5;
      const idx = (bitBuf >> bits) & 0x1f;
      if (emitted > 0 && emitted % 4 === 0) out += " ";
      out += MOCK_CROCKFORD[idx];
      emitted += 1;
    }
  }
  return out;
}

function toBase64Url(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let bin = "";
  for (const b of bytes) bin += String.fromCharCode(b);
  return btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function fromBase64Url(encoded: string): string {
  const padded = encoded.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((encoded.length + 3) % 4);
  const bin = atob(padded);
  const bytes = Uint8Array.from(bin, (c) => c.charCodeAt(0));
  return new TextDecoder().decode(bytes);
}

function cloneCloudStatus(): CloudStatusView {
  return {
    ...mockCloudStatus,
    backend: { ...mockCloudStatus.backend },
  };
}

function cloneStatus(): LanStatusView {
  return {
    ...mockStatus,
    addresses: [...mockStatus.addresses],
    hubPeers: [...mockStatus.hubPeers],
    peers: mockStatus.peers.map((p) => ({ ...p })),
    pairing: mockStatus.pairing
      ? { ...mockStatus.pairing, addresses: [...mockStatus.pairing.addresses] }
      : null,
  };
}

// ---------------------------------------------------------------------------
// Backend API wrappers
// ---------------------------------------------------------------------------

export async function getLanStatus(): Promise<LanStatusView> {
  if (!inTauri) return cloneStatus();
  return call<LanStatusView>("save_sync_lan_status", {}, mockStatus);
}

export async function renameSyncDevice(name: string): Promise<LanStatusView> {
  if (!inTauri) {
    const trimmed = name.trim();
    if (!trimmed) throw new Error(t("名称不能为空"));
    mockStatus.deviceName = trimmed;
    return cloneStatus();
  }
  return call<LanStatusView>("save_sync_rename_device", { name }, mockStatus);
}

export async function setLanSyncEnabled(enabled: boolean): Promise<LanStatusView> {
  if (!inTauri) {
    mockStatus.enabled = enabled;
    mockStatus.listening = enabled;
    if (!enabled) mockStatus.pairing = null;
    return cloneStatus();
  }
  return call<LanStatusView>("save_sync_lan_set_enabled", { enabled }, mockStatus);
}

export async function startLanPairing(ttlSecs = 180): Promise<PairingSessionView> {
  if (!inTauri) {
    mockStatus.enabled = true;
    mockStatus.listening = true;
    const mockFp128 = `${mockStatus.fingerprint}00112233445566778899aabb`;
    mockStatus.pairing = {
      code: "H7K9 M4P2",
      port: 54821,
      addresses: ["192.168.1.12:54821"],
      fingerprint: mockStatus.fingerprint,
      uri: `hitode-pair://v2?h=192.168.1.12&p=54821&k=H7K9M4P2&fp=${mockFp128}`,
      expiresAt: Date.now() + ttlSecs * 1000,
    };
    return { ...mockStatus.pairing, addresses: [...mockStatus.pairing.addresses] };
  }
  return call<PairingSessionView>("save_sync_lan_start_pairing", { ttlSecs }, mockStatus.pairing!);
}

export async function stopLanPairing(): Promise<void> {
  if (!inTauri) {
    mockStatus.pairing = null;
    mockStatus.listening = mockStatus.enabled;
    return;
  }
  await call<void>("save_sync_lan_stop_pairing", {}, undefined);
}

type QrScanResult = { status: "scanned"; uri: string } | { status: "denied" | "cancelled" | "unavailable" };

export function scanPairingQr(): Promise<QrScanResult> {
  return callHost<QrScanResult>("save_sync_scan_pairing_qr", {}, { status: "unavailable" });
}

// Keep credentials out of navigation history and the URL.
export const incomingPairing = $state<{ uri: string | null }>({ uri: null });

export async function pairLanPeer(address: string, code: string): Promise<TrustedPeer> {
  if (!inTauri) {
    const clean = address.trim();
    if (!clean) throw new Error("address required");
    const now = Date.now();
    const isDiscoveredAndroid = clean.includes("192.168.1.38");
    const peer: TrustedPeer = {
      deviceId: isDiscoveredAndroid ? "dev_preview_android" : `dev_preview_${now}`,
      deviceName: clean.includes("android") ? "Pixel 9" : "Android 平板",
      platform: "android",
      pubkeyB64: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=",
      mldsaPubkeyB64: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=",
      fingerprint: "9c12d84a",
      lastAddr: clean.startsWith("hitode-pair://") ? "192.168.1.38:52010" : clean,
      pairedAt: now,
      lastSeenAt: now,
    };
    mockStatus.enabled = true;
    mockStatus.listening = true;
    mockStatus.peers = [...mockStatus.peers, peer];
    return peer;
  }
  return call<TrustedPeer>("save_sync_lan_pair_peer", { address, code }, mockStatus.peers[0]!);
}

export async function removeLanPeer(deviceId: string): Promise<void> {
  if (!inTauri) {
    mockStatus.peers = mockStatus.peers.filter((p) => p.deviceId !== deviceId);
    mockStatus.hubPeers = mockStatus.hubPeers.filter((id) => id !== deviceId);
    mockStatus.listening = mockStatus.enabled;
    return;
  }
  await call<void>("save_sync_lan_remove_peer", { deviceId }, undefined);
}

export async function setHubAccess(deviceId: string, enabled: boolean): Promise<void> {
  if (!inTauri) {
    mockStatus.hubPeers = mockStatus.hubPeers.filter((id) => id !== deviceId);
    if (enabled) mockStatus.hubPeers.push(deviceId);
    return;
  }
  await call<void>("save_sync_set_hub_access", { deviceId, enabled }, undefined);
}

export async function discoverLanPeers(timeoutMs = 1200): Promise<DiscoveredPeer[]> {
  if (!inTauri) {
    return [
      {
        deviceId: "dev_preview_ios",
        deviceName: "iPhone 16 Pro",
        platform: "ios",
        fingerprint: "3b9e10f4",
        addr: "192.168.1.24:53104",
        paired: mockStatus.peers.some((p) => p.deviceId === "dev_preview_ios"),
      },
      {
        deviceId: "dev_preview_android",
        deviceName: "Android 平板",
        platform: "android",
        fingerprint: "9c12d84a",
        addr: "192.168.1.38:52010",
        paired: mockStatus.peers.some((p) => p.deviceId === "dev_preview_android"),
      },
    ];
  }
  return call<DiscoveredPeer[]>("save_sync_lan_discover", { timeoutMs }, []);
}

export function saveSetupProblem(error: unknown): string | null {
  const code = String(error);
  if (code.includes("save_location_unavailable")) {
    return t("此电脑无法写入同步存档。请检查存档位置或导出 ZIP。");
  }
  if (code.includes("save_variant_mismatch")) {
    return t("程序版本已更改。请新建并切换存档集，或确认兼容后绑定当前启动项。");
  }
  return null;
}

export async function getGameSyncInfo(gameId: string, launchSetId?: string): Promise<GameSyncInfoView> {
  if (!inTauri) {
    const override = mockWorkKeyOverrides[gameId] ?? null;
    const kind = mockCloudStatus.backend.kind;
    const cloudBackendKind = kind === "webDav" ? "webdav" : kind;
    return {
      gameId,
      workKey: previewWorkKey(gameId),
      workKeyOverride: override,
      lanEnabled: mockStatus.enabled,
      pairedPeerCount: mockStatus.peers.length,
      hasPendingInbox: false,
      cloudEnabled: mockCloudStatus.enabled && (!mockCloudStatus.paused ||
        mockRepositories.some(({ status }) => status.enabled && !status.paused)),
      cloudBackendKind,
      cloudAutoSyncOnLaunch: mockCloudStatus.autoSyncOnLaunch,
    };
  }
  return call<GameSyncInfoView>("save_sync_game_info", { gameId, launchSetId }, {
    gameId,
    workKey: null,
    workKeyOverride: null,
    lanEnabled: false,
    pairedPeerCount: 0,
    hasPendingInbox: false,
    cloudEnabled: false,
    cloudBackendKind: "none",
    cloudAutoSyncOnLaunch: true,
  });
}

export async function setGameWorkKey(
  gameId: string,
  workKey: string | null,
): Promise<GameSyncInfoView> {
  if (!inTauri) {
    const trimmed = workKey?.trim() || null;
    if (trimmed) mockWorkKeyOverrides[gameId] = trimmed;
    else delete mockWorkKeyOverrides[gameId];
    return getGameSyncInfo(gameId);
  }
  return call<GameSyncInfoView>("save_sync_set_work_key", { gameId, workKey }, {
    gameId,
    workKey,
    workKeyOverride: workKey,
    lanEnabled: false,
    pairedPeerCount: 0,
    hasPendingInbox: false,
    cloudEnabled: false,
    cloudBackendKind: "none",
    cloudAutoSyncOnLaunch: true,
  });
}

export async function syncGameLan(gameId: string, quick = false): Promise<LanSyncSummary> {
  if (!inTauri) {
    mockSyncCount += 1;
    const peer = mockStatus.peers[0];
    if (!peer || !mockStatus.enabled) {
      return {
        report: { gameId, workKey: previewWorkKey(gameId), outcomes: [], headPublished: false },
        syncedPeers: [],
        unreachablePeers: [],
        appliedFromInbox: false,
      };
    }
    // Alternate between clean sync and a realistic LocalVsRemote conflict in preview mode
    // so both paths can be verified interactively in the browser.
    if (!quick && mockSyncCount % 2 === 0) {
      return {
        report: {
          gameId,
          workKey: previewWorkKey(gameId),
          headPublished: false,
          outcomes: [
            {
              action: "conflict",
              kind: "localVsRemote",
              workKey: previewWorkKey(gameId),
              gameId,
              localSetId: "set_default",
              syncSetId: "default",
              setName: "default",
              local: {
                revId: "rev_local_1",
                updatedAt: Date.now() - 300_000,
                contentDigest: "aaaa",
              },
              expectedLocalHeadRev: "rev_local_1",
              remoteBranches: [
                {
                  revId: "rev_remote_1",
                  deviceId: peer.deviceId,
                  deviceName: peer.deviceName,
                  updatedAt: Date.now() - 60_000,
                  contentDigest: "bbbb",
                },
              ],
            },
          ],
        },
        syncedPeers: [peer.deviceName],
        unreachablePeers: [],
        appliedFromInbox: false,
      };
    }
    return {
      report: {
        gameId,
        workKey: previewWorkKey(gameId),
        headPublished: true,
        outcomes: [{ action: "upToDate", syncSetId: "default", revId: "rev_local_1" }],
      },
      syncedPeers: [peer.deviceName],
      unreachablePeers: [],
      appliedFromInbox: false,
    };
  }
  await prepareSubtitleSync();
  const summary = await call<LanSyncSummary>("save_sync_game_lan", { gameId, quick }, {
    report: { gameId, workKey: null, outcomes: [], headPublished: false },
    syncedPeers: [],
    unreachablePeers: [],
    appliedFromInbox: false,
  });
  mergeSubtitleSync(gameId, summary.report.subtitles);
  if (inTauri) void library.refresh();
  return summary;
}

export async function resolveSyncConflict(
  gameId: string,
  conflict: SyncConflict,
  resolution: ConflictResolution,
): Promise<ConflictResolutionResult> {
  if (!inTauri) {
    return {
      mergedRevId: "rev_merged_preview",
      activeSetId: conflict.localSetId ?? "set_default",
      forkSetIds:
        resolution.choice === "keepBoth" || resolution.choice === "keepAllRemote"
          ? ["set_fork_preview"]
          : [],
    };
  }
  return call<ConflictResolutionResult>(
    "save_sync_resolve_conflict",
    { gameId, conflict, resolution },
    { mergedRevId: "", activeSetId: "" },
  );
}

export async function resolveSyncCompat(
  gameId: string,
  mismatch: CompatMismatch,
  resolution: CompatResolution,
): Promise<SetSyncOutcome> {
  if (!inTauri) {
    return { action: "upToDate", syncSetId: mismatch.syncSetId, revId: mismatch.remoteRevId };
  }
  return call<SetSyncOutcome>(
    "save_sync_resolve_compat",
    { gameId, mismatch, resolution },
    { action: "upToDate", syncSetId: mismatch.syncSetId, revId: null },
  );
}

// ---------------------------------------------------------------------------
// Repository configuration and connection checks
// ---------------------------------------------------------------------------

export type AdditionalRepository = { id: string; status: CloudStatusView; error?: string | null };

let mockRepositories: AdditionalRepository[] = [];
const mockSecrets = new Map<string, typeof mockCloudSecrets>();

export async function listRepositories(): Promise<AdditionalRepository[]> {
  return call("save_sync_repositories", {}, mockRepositories);
}

export type PassphraseSource = { slot: string; label: string };

function mockPassphrase(input: CloudConfigureInput) {
  const slot = input.reusePassphraseFrom;
  if (!slot) return input.passphrase;
  const value = (slot === "primary" ? mockCloudSecrets : mockSecrets.get(slot))?.passphrase;
  if (!value) throw new Error(t("此位置没有已保存的口令。"));
  return value;
}

export async function configureRepository(
  id: string | null,
  input: CloudConfigureInput,
): Promise<AdditionalRepository[]> {
  if (!inTauri) {
    const previous = mockRepositories.find((entry) => entry.id === id)?.status;
    if (!mockCloudStatus.enabled || (id !== null && !previous) ||
        (previous && !sameCloudBackendIdentity(previous.backend, input.backend)) ||
        sameCloudBackendIdentity(mockCloudStatus.backend, input.backend) ||
        mockRepositories.some((entry) => entry.id !== id && sameCloudBackendIdentity(entry.status.backend, input.backend))) {
      throw new Error(t("请选择其他同步位置。"));
    }
    const status: CloudStatusView = {
      ...mockCloudStatus, paused: previous?.paused ?? false, backend: { ...input.backend }, encrypt: input.encrypt,
      hasPassword: !!(input.webdavPassword || previous?.hasPassword),
      hasSecretKey: !!(input.s3SecretAccessKey || previous?.hasSecretKey),
      hasPassphrase: input.encrypt && !!(mockPassphrase(input) || previous?.hasPassphrase),
      knownRepoId: previous?.knownRepoId ?? null,
      lastSyncedAt: previous?.lastSyncedAt ?? null,
    };
    const key = id ?? crypto.randomUUID();
    const old = mockSecrets.get(key);
    mockSecrets.set(key, {
      webdavPassword: input.webdavPassword || old?.webdavPassword || "",
      s3SecretAccessKey: input.s3SecretAccessKey || old?.s3SecretAccessKey || "",
      passphrase: input.encrypt ? mockPassphrase(input) || old?.passphrase || "" : "",
    });
    mockRepositories = id === null
      ? [...mockRepositories, { id: key, status }]
      : mockRepositories.map((entry) => entry.id === id ? { id, status } : entry);
    return mockRepositories;
  }
  return call("save_sync_repository_configure", { id, input }, []);
}

export async function setRepositoryPaused(id: string | null, paused: boolean): Promise<void> {
  if (!inTauri) {
    const status = id === null ? mockCloudStatus : mockRepositories.find(r => r.id === id)?.status;
    if (status) status.paused = paused;
    return;
  }
  return call<void>("save_sync_repository_set_paused", { id, paused }, undefined);
}

export async function removeRepository(id: string): Promise<AdditionalRepository[]> {
  if (!inTauri) {
    mockSecrets.delete(id);
    mockRepositories = mockRepositories.filter((entry) => entry.id !== id);
  }
  return call("save_sync_repository_remove", { id }, mockRepositories);
}

export async function testRepository(id: string | null, input: CloudConfigureInput | null): Promise<CloudTestResult> {
  if (!inTauri) return testCloudConnection(input);
  return call("save_sync_repository_test", { id, input }, {
    ok: false, repoExisted: false, repoEncrypted: false, deviceCount: 0,
  });
}

export async function getCloudStatus(): Promise<CloudStatusView> {
  if (!inTauri) return cloneCloudStatus();
  return call<CloudStatusView>("save_sync_cloud_status", {}, mockCloudStatus);
}

export async function configureCloud(config: CloudConfigureInput): Promise<CloudStatusView> {
  if (!inTauri) {
    const same = sameCloudBackendIdentity(mockCloudStatus.backend, config.backend);
    const nextPw =
      config.backend.kind === "webDav" || config.backend.kind === "smb"
        ? (config.webdavPassword?.trim() || (same ? mockCloudSecrets.webdavPassword : ""))
        : "";
    const nextSk =
      config.backend.kind === "s3"
        ? (config.s3SecretAccessKey?.trim() || (same ? mockCloudSecrets.s3SecretAccessKey : ""))
        : "";
    const nextPp = config.clearPassphrase
      ? ""
      : (mockPassphrase(config) || (same ? mockCloudSecrets.passphrase : ""));
    if (config.enabled && config.backend.kind !== "none" && config.encrypt && !nextPp) {
      throw new Error("encryption requires a non-empty passphrase");
    }
    mockCloudSecrets = {
      webdavPassword: nextPw,
      s3SecretAccessKey: nextSk,
      passphrase: nextPp,
    };
    mockCloudStatus = {
      paused: same && mockCloudStatus.paused,
      enabled: config.enabled && config.backend.kind !== "none",
      backend: { ...config.backend },
      encrypt: config.encrypt,
      autoSyncOnLaunch: config.autoSyncOnLaunch,
      autoSyncOnExit: config.autoSyncOnExit,
      hasPassword: Boolean(nextPw),
      hasSecretKey: Boolean(nextSk),
      hasPassphrase: Boolean(nextPp),
      knownRepoId: same ? mockCloudStatus.knownRepoId : null,
      lastSyncedAt: same ? mockCloudStatus.lastSyncedAt : null,
    };
    return cloneCloudStatus();
  }
  return call<CloudStatusView>("save_sync_cloud_configure", { config }, mockCloudStatus);
}

export async function clearCloudConfig(): Promise<CloudStatusView> {
  if (!inTauri) {
    const promoted = mockRepositories[0];
    if (promoted) {
      mockCloudStatus = { ...promoted.status, autoSyncOnLaunch: mockCloudStatus.autoSyncOnLaunch, autoSyncOnExit: mockCloudStatus.autoSyncOnExit };
      mockCloudSecrets = mockSecrets.get(promoted.id)!;
      await removeRepository(promoted.id);
      return cloneCloudStatus();
    }
    mockCloudSecrets = { webdavPassword: "", s3SecretAccessKey: "", passphrase: "" };
    mockPendingCloud = [];
    mockCloudStatus = {
      paused: false,
      enabled: false,
      backend: { kind: "none" },
      encrypt: true,
      autoSyncOnLaunch: true,
      autoSyncOnExit: true,
      hasPassword: false,
      hasSecretKey: false,
      hasPassphrase: false,
      knownRepoId: null,
      lastSyncedAt: null,
    };
    return cloneCloudStatus();
  }
  return call<CloudStatusView>("save_sync_cloud_clear", {}, mockCloudStatus);
}

export async function generateCloudPassphrase(): Promise<string> {
  if (!inTauri) return mockGeneratePassphrase();
  return call<string>("save_sync_cloud_generate_passphrase", {}, mockGeneratePassphrase());
}

export async function exportCloudPassphrase(id: string | null = null): Promise<string | null> {
  if (!inTauri) return (id ? mockSecrets.get(id) : mockCloudSecrets)?.passphrase || null;
  return call<string | null>("save_sync_cloud_export_passphrase", { id }, null);
}

export async function exportCloudCredential(id: string | null, field: "password" | "secretKey") {
  if (!inTauri) {
    const saved = id ? mockSecrets.get(id) : mockCloudSecrets;
    return (field === "password" ? saved?.webdavPassword : saved?.s3SecretAccessKey) || null;
  }
  return call<string | null>("save_sync_cloud_export_credential", { id, field }, null);
}

export async function exportCloudBundle(protectCode?: string | null, id: string | null = null): Promise<string> {
  if (!inTauri) {
    const view = id ? mockRepositories.find((r) => r.id === id)?.status : mockCloudStatus;
    const secrets = id ? mockSecrets.get(id) : mockCloudSecrets;
    if (!secrets || !view?.enabled || !["webDav", "s3", "smb"].includes(view.backend.kind)) {
      throw new Error("cloud sync is not configured");
    }
    const payload = JSON.stringify({
      v: 2,
      backend: view.backend,
      encrypt: view.encrypt,
      autoSyncOnLaunch: view.autoSyncOnLaunch,
      autoSyncOnExit: view.autoSyncOnExit,
      webdavPassword: secrets.webdavPassword || undefined,
      s3SecretAccessKey: secrets.s3SecretAccessKey || undefined,
      passphrase: view.encrypt ? secrets.passphrase || undefined : undefined,
      knownRepoId: view.knownRepoId ?? undefined,
      _pin: protectCode?.trim() || undefined,
    });
    const prefix = protectCode?.trim() ? "hitode-cloud://v2e#" : "hitode-cloud://v2#";
    return prefix + toBase64Url(payload);
  }
  return call<string>(
    "save_sync_cloud_export_bundle",
    { id, protectCode: protectCode?.trim() ? protectCode.trim() : null },
    "",
  );
}

export async function importCloudBundle(
  bundle: string,
  protectCode?: string | null,
  additional = false,
): Promise<CloudStatusView> {
  if (!inTauri) {
    const trimmed = bundle.trim();
    const isEncrypted = trimmed.startsWith("hitode-cloud://v2e#");
    const isPlain = trimmed.startsWith("hitode-cloud://v2#");
    if (!isEncrypted && !isPlain) {
      throw new Error("invalid Hitode cloud config string");
    }
    if (isEncrypted && !protectCode?.trim()) {
      throw new Error("this config bundle requires a transfer protection code");
    }
    const raw = trimmed.slice(trimmed.indexOf("#") + 1);
    const parsed = JSON.parse(fromBase64Url(raw)) as {
      v: number;
      backend: CloudBackendConfig;
      encrypt: boolean;
      autoSyncOnLaunch: boolean;
      autoSyncOnExit: boolean;
      webdavPassword?: string;
      s3SecretAccessKey?: string;
      passphrase?: string;
      knownRepoId?: string;
      _pin?: string;
    };
    if (isEncrypted && parsed._pin && parsed._pin !== protectCode?.trim()) {
      throw new Error("invalid transfer protection code or corrupted config bundle");
    }
    if (additional) {
      const rows = await configureRepository(null, { ...parsed, enabled: true });
      rows[rows.length - 1]!.status.knownRepoId = parsed.knownRepoId ?? null;
      return cloneCloudStatus();
    }
    mockCloudSecrets = {
      webdavPassword: parsed.webdavPassword ?? "",
      s3SecretAccessKey: parsed.s3SecretAccessKey ?? "",
      passphrase: parsed.encrypt ? (parsed.passphrase ?? "") : "",
    };
    mockCloudStatus = {
      paused: false,
      enabled: parsed.backend.kind !== "none",
      backend: { ...parsed.backend },
      encrypt: parsed.encrypt,
      autoSyncOnLaunch: parsed.autoSyncOnLaunch,
      autoSyncOnExit: parsed.autoSyncOnExit,
      hasPassword: Boolean(mockCloudSecrets.webdavPassword),
      hasSecretKey: Boolean(mockCloudSecrets.s3SecretAccessKey),
      hasPassphrase: Boolean(mockCloudSecrets.passphrase),
      knownRepoId: parsed.knownRepoId ?? null,
      lastSyncedAt: null,
    };
    return cloneCloudStatus();
  }
  return call<CloudStatusView>(
    "save_sync_cloud_import_bundle",
    { bundle, additional, protectCode: protectCode?.trim() ? protectCode.trim() : null },
    mockCloudStatus,
  );
}

export async function testCloudConnection(
  config?: CloudConfigureInput | null,
): Promise<CloudTestResult> {
  if (!inTauri) {
    if (config) mockPassphrase(config);
    const encrypt = config ? config.encrypt : mockCloudStatus.encrypt;
    const existed =
      mockCloudStatus.enabled &&
      (!config || sameCloudBackendIdentity(mockCloudStatus.backend, config.backend));
    return {
      ok: true,
      repoExisted: existed,
      repoEncrypted: existed ? encrypt : false,
      deviceCount: existed ? 2 : 0,
    };
  }
  return call<CloudTestResult>("save_sync_cloud_test", { config: config ?? null }, {
    ok: false,
    repoExisted: false,
    repoEncrypted: false,
    deviceCount: 0,
  });
}

export async function syncGameCloud(gameId: string, quick = false): Promise<GameSyncReport> {
  if (!inTauri) {
    for (const status of [mockCloudStatus, ...mockRepositories.map(entry => entry.status)]) {
      if (status.enabled && !status.paused) status.lastSyncedAt = Date.now();
    }
    mockPendingCloud = mockPendingCloud.filter((entry) => entry.gameId !== gameId);
    return {
      gameId,
      workKey: previewWorkKey(gameId),
      headPublished: true,
      outcomes: [{ action: "upToDate", syncSetId: "default", revId: "rev_cloud_1" }],
    };
  }
  await prepareSubtitleSync();
  const report = await call<GameSyncReport>("save_sync_game_cloud", { gameId, quick }, {
    gameId,
    workKey: null,
    outcomes: [],
    headPublished: false,
  });
  mergeSubtitleSync(gameId, report.subtitles);
  if (inTauri) void library.refresh();
  return report;
}

export async function syncAllCloud(): Promise<CloudBatchSyncReport> {
  if (!inTauri) {
    for (const status of [mockCloudStatus, ...mockRepositories.map(entry => entry.status)]) {
      if (status.enabled && !status.paused) status.lastSyncedAt = Date.now();
    }
    mockPendingCloud = [];
    return {
      attempted: 3,
      uploaded: 2,
      pulled: 0,
      upToDate: 1,
      conflicts: 0,
      failed: 0,
      remaining: [],
      health: {
        status: "connected",
        checkedAt: Date.now(),
        error: null,
        repositories: mockRepositories.map((r) => ({ id: r.id, status: "connected", checkedAt: Date.now(), error: null })),
      },
    };
  }
  await prepareSubtitleSync();
  const report = await call<CloudBatchSyncReport>("save_sync_cloud_sync_all", {}, {
    attempted: 0,
    uploaded: 0,
    pulled: 0,
    upToDate: 0,
    conflicts: 0,
    failed: 0,
    remaining: [],
    health: { status: "disabled", checkedAt: Date.now(), error: null, repositories: [] },
  });
  void library.refresh();
  return report;
}

export async function overwriteGameCloud(gameId: string): Promise<GameSyncReport> {
  if (!inTauri) {
    mockPendingCloud = mockPendingCloud.filter((entry) => entry.gameId !== gameId);
    return {
      gameId,
      workKey: previewWorkKey(gameId),
      headPublished: true,
      outcomes: [{ action: "pushed", syncSetId: "default", revId: "rev_cloud_overwrite", blobsUploaded: 1 }],
    };
  }
  await prepareSubtitleSync();
  const report = await call<GameSyncReport>("save_sync_cloud_overwrite", { gameId }, {
    gameId,
    workKey: null,
    outcomes: [],
    headPublished: false,
  });
  mergeSubtitleSync(gameId, report.subtitles);
  void library.refresh();
  return report;
}

export async function prefetchCloud(): Promise<void> {
  return call<void>("save_sync_cloud_prefetch", {}, undefined);
}

export async function probeCloudHealth(): Promise<CloudProbeView> {
  if (!inTauri) {
    const checkedAt = Date.now();
    const repositories: RepositoryProbe[] = [{ id: null, status: mockCloudStatus }, ...mockRepositories]
      .filter(r => r.status.enabled)
      .map(({ id, status }) => ({ id, status: status.paused ? "paused" : "connected", checkedAt, error: null }));
    return {
      repositories,
      status: !repositories.length ? "disabled" : repositories.every(r => r.status === "paused") ? "paused" : "connected",
      checkedAt,
      error: null,
    };
  }
  return call<CloudProbeView>("save_sync_cloud_probe", {}, {
    status: "disabled",
    checkedAt: Date.now(),
    error: null,
  });
}

export async function listPendingCloud(): Promise<PendingCloudEntry[]> {
  if (!inTauri) {
    return mockPendingCloud.map((entry) => ({ ...entry }));
  }
  return call<PendingCloudEntry[]>("save_sync_cloud_pending", {}, []);
}

export async function retryPendingCloud(
  includeAuth = false,
  gameId?: string | null,
): Promise<CloudRetrySummary> {
  if (!inTauri) {
    const target = gameId ?? null;
    const toRetry = mockPendingCloud.filter(
      (entry) =>
        (!target || entry.gameId === target) &&
        entry.reason !== "conflict" &&
        (includeAuth || entry.reason !== "auth"),
    );
    const attempted = toRetry.length;
    const retriedIds = new Set(toRetry.map((e) => e.gameId));
    mockPendingCloud = mockPendingCloud.filter((entry) => !retriedIds.has(entry.gameId));
    if (attempted > 0 && !mockCloudStatus.paused) mockCloudStatus.lastSyncedAt = Date.now();
    return {
      attempted,
      synced: attempted,
      remaining: mockPendingCloud.map((e) => ({ ...e })),
      health: await probeCloudHealth(),
    };
  }
  return call<CloudRetrySummary>(
    "save_sync_cloud_retry_pending",
    { includeAuth, gameId: gameId ?? null },
    {
      attempted: 0,
      synced: 0,
      remaining: [],
      health: {
        status: "disabled",
        checkedAt: Date.now(),
        error: null,
      },
    },
  );
}

export async function probeLanPresence(full = false): Promise<LanProbeResult> {
  if (!inTauri) {
    const now = Date.now();
    const peers: LanPeerPresenceView[] = mockStatus.enabled
      ? mockStatus.peers.map((peer, idx) => ({
          deviceId: peer.deviceId,
          online: idx === 0,
          lastSeenAt: idx === 0 ? now : peer.lastSeenAt,
          addr: peer.lastAddr,
        }))
      : [];
    return {
      peers,
      pulledGames: 0,
      pushedGames: 0,
      pendingGames: 0,
    };
  }
  return call<LanProbeResult>("save_sync_lan_probe", { full }, {
    peers: [],
    pulledGames: 0,
    pushedGames: 0,
    pendingGames: 0,
  });
}

type CloudDelivery = { followUp?: GameSyncReport };

export async function resolveSyncConflictCloud(
  gameId: string,
  conflict: SyncConflict,
  resolution: ConflictResolution,
): Promise<ConflictResolutionResult & CloudDelivery> {
  if (!inTauri) {
    return {
      mergedRevId: "rev_merged_cloud",
      activeSetId: conflict.localSetId ?? "set_default",
      forkSetIds: [],
    };
  }
  return call<ConflictResolutionResult & CloudDelivery>(
    "save_sync_resolve_conflict_cloud",
    { gameId, conflict, resolution },
    { mergedRevId: "", activeSetId: "" },
  );
}

export async function resolveSyncCompatCloud(
  gameId: string,
  mismatch: CompatMismatch,
  resolution: CompatResolution,
): Promise<SetSyncOutcome & CloudDelivery> {
  if (!inTauri) {
    return { action: "upToDate", syncSetId: mismatch.syncSetId, revId: mismatch.remoteRevId };
  }
  return call<SetSyncOutcome & CloudDelivery>(
    "save_sync_resolve_compat_cloud",
    { gameId, mismatch, resolution },
    { action: "upToDate", syncSetId: mismatch.syncSetId, revId: null },
  );
}

// ---------------------------------------------------------------------------
// Reactive LAN & Cloud status stores (used by Settings row and SaveSync page)
// ---------------------------------------------------------------------------

class LanSyncStore {
  status = $state<LanStatusView | null>(null);
  loaded = $state(false);
  presence = $state<Record<string, LanPeerPresenceView>>({});
  probing = $state(false);
  probed = $state(false);
  pendingGames = $state(0);

  #inFlight: Promise<LanProbeResult | null> | null = null;
  #inFlightFull = false;
  #queuedFull = false;

  #statusRequest = new RequestSequence();

  invalidateStatus() {
    this.#statusRequest.invalidate();
  }

  async refresh(): Promise<LanStatusView> {
    const current = this.#statusRequest.begin();
    const view = await getLanStatus();
    if (!current()) return this.status ?? view;
    this.status = view;
    this.loaded = true;
    if (!view.enabled || view.peers.length === 0) {
      this.presence = {};
      this.pendingGames = 0;
    }
    return view;
  }

  async probe(full = false): Promise<LanProbeResult | null> {
    if (!this.loaded) {
      try {
        await this.refresh();
      } catch {
        return null;
      }
    }
    if (!this.enabled || this.peerCount === 0) {
      this.presence = {};
      this.pendingGames = 0;
      this.probed = true;
      return null;
    }
    if (this.#inFlight) {
      if (full && !this.#inFlightFull) {
        this.#queuedFull = true;
      }
      return this.#inFlight;
    }
    this.probing = true;
    this.#inFlightFull = full;
    this.#queuedFull = false;
    const task = probeLanPresence(full)
      .then((res) => {
        const next: Record<string, LanPeerPresenceView> = {};
        for (const p of res.peers) {
          next[p.deviceId] = p;
        }
        for (const id of Object.keys(this.dismissedOffers)) {
          if (!next[id] || (next[id].online && !next[id].offered)) delete this.dismissedOffers[id];
        }
        this.presence = next;
        this.pendingGames = res.pendingGames;
        this.probed = true;
        if (this.status) {
          this.status = {
            ...this.status,
            peers: this.status.peers.map((peer) => {
              const live = next[peer.deviceId];
              if (!live?.lastSeenAt) return peer;
              return {
                ...peer,
                lastSeenAt: live.lastSeenAt,
                lastAddr: live.addr ?? peer.lastAddr,
              };
            }),
          };
        }
        return res;
      })
      .catch(() => null)
      .finally(() => {
        this.probing = false;
        this.#inFlight = null;
        this.#inFlightFull = false;
        if (this.#queuedFull) {
          this.#queuedFull = false;
          void this.probe(true);
        }
      });
    this.#inFlight = task;
    return task;
  }

  get cloudOffers() {
    return this.enabled ? (this.status?.peers ?? []).filter(peer =>
      this.isOnline(peer.deviceId) && this.presence[peer.deviceId]?.cloudOffer) : [];
  }

  get computers() {
    return pairedComputers(this.status?.peers ?? [], this.presence);
  }

  dismissedOffers = $state<Record<string, boolean>>({});

  get peerCount(): number {
    return this.status?.peers.length ?? 0;
  }

  get enabled(): boolean {
    return this.status?.enabled ?? true;
  }

  get onlineCount(): number {
    const peers = this.status?.peers ?? [];
    let n = 0;
    for (const peer of peers) {
      if (this.presence[peer.deviceId]?.online) n += 1;
    }
    return n;
  }

  isOnline(deviceId: string): boolean {
    return Boolean(this.presence[deviceId]?.online);
  }
}

class CloudSyncStore {
  repositories = $state<AdditionalRepository[]>([]);
  probes = $state<RepositoryProbe[]>([]);

  recordTest(id: string | null, error: string | null): void {
    const status = error === null ? "connected" : classifyCloudErrorText(error) === "auth" ? "auth_error" : "offline";
    this.probes = [...this.probes.filter((p) => p.id !== id), { id, error, status, checkedAt: Date.now() }];
    this.health = aggregateHealth(this.probes, this.repositories.length + 1);
    if (this.repositories.length === 0) this.checkedAt = Date.now();
    this.lastError = this.probes.find((p) => p.status === "auth_error")?.error ??
      this.probes.find((p) => p.error)?.error ?? null;
  }

  status = $state<CloudStatusView | null>(null);
  loaded = $state(false);
  health = $state<CloudHealthStatus>("unknown");
  checkedAt = $state<number | null>(null);
  lastError = $state<string | null>(null);
  pending = $state<PendingCloudEntry[]>([]);
  probing = $state(false);
  retrying = $state(false);
  syncingAll = $state(false);
  toast = $state<CloudSyncToast | null>(null);

  #configEpoch = 0;
  #probeInFlight: Promise<CloudProbeView | null> | null = null;
  #probeEpoch = 0;
  #retryInFlight: Promise<CloudRetrySummary | null> | null = null;
  #retryIncludeAuth = false;
  #queuedRetryIncludeAuth = false;
  #uploadDelayTimer: ReturnType<typeof setTimeout> | null = null;
  #uploadDelayGameId: string | null = null;
  #successDismissTimer: ReturnType<typeof setTimeout> | null = null;

  /** Bumps config epoch so stale in-flight probes/retries from an older config are discarded. */
  notifyConfigChanged(): void {
    this.#configEpoch += 1;
    this.health = "unknown";
    this.probes = [];
    this.checkedAt = null;
    this.lastError = null;
  }

  async configurationSaved(retryCredentials = false): Promise<void> {
    this.notifyConfigChanged();
    await this.refresh();
    if (!this.enabled) return;
    // Keep local controls available while the new destinations are checked.
    void this.probe(true).then(result => {
      if (retryCredentials && result?.status === "connected" && hasRetryablePending(this.pending, true)) {
        void this.retryPending(true);
      }
    });
  }

  async refresh(): Promise<CloudStatusView> {
    const prevBackend = this.status?.backend;
    const epoch = this.#configEpoch;
    const [repositories, view, pending] = await Promise.all([
      listRepositories(),
      getCloudStatus(),
      listPendingCloud().catch(() => [] as PendingCloudEntry[]),
    ]);
    if (epoch !== this.#configEpoch) return this.status ?? view;
    this.repositories = repositories;
    const backendChanged =
      prevBackend !== undefined && !sameCloudBackendIdentity(prevBackend, view.backend);
    if (backendChanged) {
      this.notifyConfigChanged();
    }
    this.status = view;
    this.loaded = true;
    if (!view.enabled) {
      this.health = "disabled";
      this.lastError = null;
      this.pending = [];
      this.checkedAt = null;
    } else if (epoch === this.#configEpoch || backendChanged) {
      this.pending = pending;
      if (view.paused && repositories.every(entry => entry.status.paused)) {
        this.health = "paused";
        this.dismissToast();
        this.lastError = null;
      } else if (this.health === "disabled" || this.health === "paused" || backendChanged) {
        this.health = "unknown";
      }
    }
    return view;
  }

  async refreshPending(): Promise<PendingCloudEntry[]> {
    if (!this.enabled) {
      this.pending = [];
      return [];
    }
    const epoch = this.#configEpoch;
    try {
      const list = await listPendingCloud();
      if (epoch === this.#configEpoch) {
        this.pending = list;
      }
      return this.pending;
    } catch {
      return this.pending;
    }
  }

  async probe(force = false): Promise<CloudProbeView | null> {
    if (!this.loaded) {
      try {
        await this.refresh();
      } catch {
        return null;
      }
    }
    if (!this.enabled) {
      this.health = "disabled";
      this.lastError = null;
      return null;
    }
    if (this.health === "paused") return null;
    if (!shouldProbeCloud(this.enabled, this.checkedAt, Date.now(), force)) {
      if (this.health === "connected" && hasRetryablePending(this.pending, false)) {
        void this.retryPending(false);
      }
      return null;
    }
    const epoch = this.#configEpoch;
    if (this.#probeInFlight && this.#probeEpoch === epoch && !force) {
      return this.#probeInFlight;
    }
    this.probing = true;
    this.#probeEpoch = epoch;
    if (force || this.health === "unknown") {
      this.health = "checking";
    }
    const task = probeCloudHealth()
      .then((res) => {
        if (epoch !== this.#configEpoch) return null;
        this.probes = res.repositories ?? [];
        this.health = res.status;
        this.checkedAt = res.checkedAt;
        this.lastError = res.error;
        if ((res.status === "connected" || this.probes.some((p) => p.status === "connected")) && hasRetryablePending(this.pending, false)) {
          void this.retryPending(false);
        }
        return res;
      })
      .catch((err) => {
        if (epoch !== this.#configEpoch) return null;
        const msg = String(err);
        const kind = classifyCloudErrorText(msg);
        this.health = kind === "auth" ? "auth_error" : "offline";
        this.checkedAt = Date.now();
        this.lastError = msg;
        return null;
      })
      .finally(() => {
        if (this.#probeInFlight === task) {
          this.probing = false;
          this.#probeInFlight = null;
        }
      });
    this.#probeInFlight = task;
    return task;
  }

  async syncAll(): Promise<CloudBatchSyncReport | null> {
    if (!this.enabled || this.health === "paused" || this.syncingAll) return null;
    const epoch = this.#configEpoch;
    this.syncingAll = true;
    try {
      const report = await syncAllCloud();
      if (epoch !== this.#configEpoch) return null;
      this.pending = report.remaining;
      this.probes = report.health.repositories ?? [];
      this.health = report.health.status;
      this.checkedAt = report.health.checkedAt;
      this.lastError = report.health.error;
      return report;
    } finally {
      this.syncingAll = false;
    }
  }

  async retryPending(
    includeAuth = false,
    gameId?: string | null,
  ): Promise<CloudRetrySummary | null> {
    if (!this.enabled || this.health === "paused") return null;
    if (this.#retryInFlight) {
      if (includeAuth && !this.#retryIncludeAuth) {
        this.#queuedRetryIncludeAuth = true;
      }
      return this.#retryInFlight;
    }
    const epoch = this.#configEpoch;
    this.retrying = true;
    this.#retryIncludeAuth = includeAuth;
    this.#queuedRetryIncludeAuth = false;
    const task = retryPendingCloud(includeAuth, gameId)
      .then((summary) => {
        if (epoch !== this.#configEpoch) return null;
        this.pending = summary.remaining;
        this.probes = summary.health.repositories ?? [];
        this.health = summary.health.status;
        this.checkedAt = summary.health.checkedAt;
        this.lastError = summary.health.error;
        if (summary.synced > 0 && this.status && !this.status.paused) {
          this.status = { ...this.status, lastSyncedAt: Date.now() };
        }
        if (
          this.toast &&
          (this.toast.kind === "failed" || this.toast.kind === "uploading") &&
          !summary.remaining.some((entry) => entry.gameId === this.toast?.gameId)
        ) {
          this.#showBriefSuccess(this.toast.gameId, this.toast.gameTitle);
        }
        return summary;
      })
      .catch((err) => {
        if (epoch === this.#configEpoch) this.markError(String(err));
        return null;
      })
      .finally(() => {
        if (this.#retryInFlight === task) {
          this.retrying = false;
          this.#retryInFlight = null;
          this.#retryIncludeAuth = false;
          if (this.#queuedRetryIncludeAuth && epoch === this.#configEpoch) {
            this.#queuedRetryIncludeAuth = false;
            void this.retryPending(true);
          }
        }
      });
    this.#retryInFlight = task;
    return task;
  }

  handleSyncEvent(event: CloudSyncEvent): void {
    if (this.health === "paused") {
      this.dismissToast();
      void this.refreshPending();
      return;
    }
    if (event.phase === "started") {
      this.#clearUploadDelayTimer();
      this.#uploadDelayGameId = event.gameId;
      this.#uploadDelayTimer = setTimeout(() => {
        this.#uploadDelayTimer = null;
        this.#uploadDelayGameId = null;
        this.toast = {
          kind: "uploading",
          gameId: event.gameId,
          gameTitle: event.gameTitle,
          reason: null,
          error: null,
        };
      }, UPLOAD_TOAST_DELAY_MS);
      return;
    }

    if (this.#uploadDelayGameId === event.gameId) {
      this.#clearUploadDelayTimer();
    }

    if (event.phase === "succeeded") {
      const wasShowingUploading =
        this.toast?.kind === "uploading" && this.toast.gameId === event.gameId;
      this.markSynced(event.gameId);
      if (wasShowingUploading) {
        this.#showBriefSuccess(event.gameId, event.gameTitle);
      }
      return;
    }

    if (event.phase === "conflict") {
      this.#clearSuccessDismissTimer();
      this.#upsertPending(event.gameId, "conflict", event.error);
      void this.refreshPending();
      this.toast = {
        kind: "conflict",
        gameId: event.gameId,
        gameTitle: event.gameTitle,
        reason: "conflict",
        error: event.error,
      };
      return;
    }

    // phase === "failed"
    this.#clearSuccessDismissTimer();
    const reason: PendingCloudReason =
      event.reason === "auth"
        ? "auth"
        : event.reason === "offline"
          ? "offline"
          : "error";
    this.#upsertPending(event.gameId, reason, event.error);
    void this.refreshPending();
    if (reason === "auth") {
      this.health = "auth_error";
      this.checkedAt = Date.now();
      this.lastError = event.error;
    } else if (reason === "offline") {
      this.markOffline();
      if (this.health !== "auth_error") this.lastError = event.error;
    }
    this.toast = {
      kind: "failed",
      gameId: event.gameId,
      gameTitle: event.gameTitle,
      reason,
      error: event.error,
    };
  }

  dismissToast(): void {
    this.#clearToastTimers();
    this.toast = null;
  }

  /** Marks an actual save sync as confirmed; updates lastSyncedAt and clears matching game outbox/toast. */
  async afterChoice(gameId: string, { followUp }: CloudDelivery): Promise<void> {
    // The backend also compares generations. Never clear a newer task on
    // the strength of an earlier choice, even for the same game.
    const pending = await this.refreshPending();
    if (choiceDelivered(gameId, followUp, pending)) {
      this.markSynced(gameId);
    }
  }

  markSynced(gameId?: string): void {
    if (!this.enabled || this.health === "paused") return;
    const now = Date.now();
    if (!this.repositories.length) this.recordTest(null, null);
    if (this.status && !this.status.paused) {
      this.status = { ...this.status, lastSyncedAt: now };
    }
    if (gameId) {
      this.pending = this.pending.filter((entry) => entry.gameId !== gameId);
      if (this.toast && this.toast.gameId === gameId && this.toast.kind !== "succeeded") {
        this.toast = null;
      }
    }
  }

  markOffline(): void {
    if (!this.enabled || this.health === "paused") return;
    if (this.probes.some((probe) => probe.status === "auth_error")) return;
    this.health = this.repositories.length && this.probes.some((probe) => probe.status === "connected")
      ? "degraded" : "offline";
    this.checkedAt = null;
  }

  markError(err: string): void {
    if (!this.enabled || this.health === "paused") return;
    const kind = classifyCloudErrorText(err);
    if (kind === "auth") {
      this.health = "auth_error";
      this.checkedAt = null;
    } else {
      this.markOffline();
      if (this.health === "auth_error") return;
    }
    this.lastError = err;
  }

  pendingFor(gameId: string): PendingCloudEntry | undefined {
    return this.pending.find((entry) => entry.gameId === gameId);
  }

  get enabled(): boolean {
    return this.status?.enabled ?? false;
  }

  get backendLabel(): string {
    if (!this.status) return "";
    return cloudService(this.status.backend);
  }

  get attentionTone(): AttentionDotTone {
    return cloudAttentionTone(this.enabled, this.health, this.pending);
  }

  #upsertPending(gameId: string, reason: PendingCloudReason, lastError: string | null): void {
    const next: PendingCloudEntry = {
      gameId,
      updatedAt: Date.now(),
      reason,
      lastError,
    };
    const rest = this.pending.filter((entry) => entry.gameId !== gameId);
    this.pending = [...rest, next];
  }

  #showBriefSuccess(gameId: string, gameTitle: string): void {
    this.#clearSuccessDismissTimer();
    this.toast = {
      kind: "succeeded",
      gameId,
      gameTitle,
      reason: null,
      error: null,
    };
    this.#successDismissTimer = setTimeout(() => {
      this.#successDismissTimer = null;
      if (this.toast?.kind === "succeeded") this.toast = null;
    }, UPLOAD_SUCCESS_TOAST_MS);
  }

  #clearUploadDelayTimer(): void {
    if (this.#uploadDelayTimer !== null) {
      clearTimeout(this.#uploadDelayTimer);
      this.#uploadDelayTimer = null;
    }
    this.#uploadDelayGameId = null;
  }

  #clearSuccessDismissTimer(): void {
    if (this.#successDismissTimer !== null) {
      clearTimeout(this.#successDismissTimer);
      this.#successDismissTimer = null;
    }
  }

  #clearToastTimers(): void {
    this.#clearUploadDelayTimer();
    this.#clearSuccessDismissTimer();
  }
}

export const lanSync = new LanSyncStore();
export const cloudSync = new CloudSyncStore();

export function cloudService(backend: CloudBackendConfig): string {
  if (backend.kind === "hub" && !backend.peer) return t("本机托管");
  return cloudServiceName(repositoryDraft(backend).kind);
}

export function cloudServiceName(kind: RepositoryKind): string {
  switch (kind) {
    case "webDav": return "WebDAV";
    case "r2": return "Cloudflare R2";
    case "s3": return t("S3 兼容");
    case "hub": return t("托管设备");
    case "smb": return "SMB";
    case "directory": return t("本地文件夹");
    case "none": return t("同步位置");
  }
}

export function labelFor(backend: CloudBackendConfig) {
  switch (backend.kind) {
    case "none": return t("选项|关闭");
    case "directory": return displayWinPath(backend.path);
    case "hub": return !backend.peer
      ? t("本机") : lanSync.status?.peers.find((p) => p.deviceId === backend.peer)?.deviceName ?? t("设备未配对");
    case "smb": return [backend.server, backend.share, backend.folder].filter(Boolean).join("/");
    case "webDav": return backend.url;
    case "s3": return [backend.endpoint, backend.bucket, backend.prefix].filter(Boolean).join("/");
  }
}

/**
 * Coordinates one-shot startup/foreground/network-restore health probes,
 * bounded exponential backoff retry ONLY while retryable cloud outbox items
 * exist, and lightweight foreground-only LAN UDP heartbeats. Pauses while a
 * game is active or the app is in the background.
 */
export function startSyncCoordinator(isGameActive: () => boolean): () => void {
  let stopped = false;
  let startupTimer: ReturnType<typeof setTimeout> | null = null;
  let lanWakeTimer: ReturnType<typeof setTimeout> | null = null;
  let cloudBackoffTimer: ReturnType<typeof setTimeout> | null = null;
  let cloudBackoffAttempt = 0;
  let lanInterval: ReturnType<typeof setInterval> | null = null;

  const clearCloudBackoff = () => {
    if (cloudBackoffTimer !== null) {
      clearTimeout(cloudBackoffTimer);
      cloudBackoffTimer = null;
    }
  };

  const scheduleCloudBackoff = () => {
    clearCloudBackoff();
    if (stopped || !cloudSync.enabled || cloudSync.health === "paused" || !hasRetryablePending(cloudSync.pending, false)) {
      cloudBackoffAttempt = 0;
      return;
    }
    const delay = nextRetryBackoffMs(cloudBackoffAttempt);
    cloudBackoffTimer = setTimeout(() => {
      cloudBackoffTimer = null;
      if (stopped || !cloudSync.enabled || cloudSync.health === "paused" || !hasRetryablePending(cloudSync.pending, false)) {
        cloudBackoffAttempt = 0;
        return;
      }
      if (document.hidden || isGameActive()) {
        // Re-check later once foregrounded; do not burn attempts while hidden or playing.
        scheduleCloudBackoff();
        return;
      }
      cloudBackoffAttempt += 1;
      void cloudSync.retryPending(false).finally(() => {
        if (!hasRetryablePending(cloudSync.pending, false)) {
          cloudBackoffAttempt = 0;
        } else {
          scheduleCloudBackoff();
        }
      });
    }, delay);
  };

  const unlisten = onHostEvent<CloudSyncEvent>("cloud_sync_status", (event) => {
    cloudSync.handleSyncEvent(event);
    if (event.phase === "failed" && event.reason !== "auth") {
      cloudBackoffAttempt = 0;
      scheduleCloudBackoff();
    } else if (event.phase === "succeeded" && !hasRetryablePending(cloudSync.pending, false)) {
      cloudBackoffAttempt = 0;
      clearCloudBackoff();
    }
  });

  const runInitial = async () => {
    if (stopped) return;
    await Promise.all([
      lanSync.refresh().catch(() => null),
      cloudSync.refresh().catch(() => null),
    ]);
    if (stopped || document.hidden || isGameActive()) return;
    if (cloudSync.enabled) {
      void cloudSync.probe(false).finally(() => {
        if (hasRetryablePending(cloudSync.pending, false)) scheduleCloudBackoff();
      });
    }
    if (lanSync.enabled && lanSync.peerCount > 0) {
      void lanSync.probe(true);
    }
  };

  // Defer initial probe slightly so first paint and library loading stay instant.
  startupTimer = setTimeout(() => {
    startupTimer = null;
    void runInitial();
  }, 600);

  // Child effect cancels the timer on game start, pause, hide or coordinator teardown.
  let visible = $state(document.visibilityState === "visible");
  let lastPrefetch = $state(-Infinity);
  const idleDelay = () => cloudPrefetchDelay({
    supported: device.saveSync, enabled: cloudSync.enabled, health: cloudSync.health,
    visible: visible && document.visibilityState === "visible", playing: isGameActive(),
  }, performance.now() - lastPrefetch);
  $effect(() => {
    const delay = idleDelay();
    if (delay === null) return;
    const timer = setTimeout(() => {
      if (stopped || idleDelay() === null) return;
      lastPrefetch = performance.now();
      void prefetchCloud().catch(() => {});
    }, delay);
    return () => clearTimeout(timer);
  });

  const onVisible = () => {
    visible = document.visibilityState === "visible";
    if (stopped || document.hidden || isGameActive()) return;
    if (cloudSync.enabled) {
      void cloudSync.probe(false).finally(() => {
        if (hasRetryablePending(cloudSync.pending, false)) scheduleCloudBackoff();
      });
    }
    if (lanWakeTimer !== null) clearTimeout(lanWakeTimer);
    lanWakeTimer = setTimeout(() => {
      lanWakeTimer = null;
      if (stopped || document.hidden || isGameActive()) return;
      if (lanSync.enabled && lanSync.peerCount > 0) {
        void lanSync.probe(true);
      }
    }, 1500);
  };

  const onOnline = () => {
    if (stopped || document.hidden || isGameActive()) return;
    cloudBackoffAttempt = 0;
    if (cloudSync.enabled) {
      void cloudSync.probe(true).finally(() => {
        if (hasRetryablePending(cloudSync.pending, false)) scheduleCloudBackoff();
      });
    }
    if (lanSync.enabled && lanSync.peerCount > 0) {
      void lanSync.probe(true);
    }
  };

  const onOffline = () => {
    if (stopped) return;
    cloudSync.markOffline();
  };

  document.addEventListener("visibilitychange", onVisible);
  window.addEventListener("online", onOnline);
  window.addEventListener("offline", onOffline);

  lanInterval = setInterval(() => {
    if (stopped || document.hidden || isGameActive()) return;
    if (lanSync.enabled && lanSync.peerCount > 0) {
      void lanSync.probe(false);
    }
  }, LAN_HEARTBEAT_INTERVAL_MS);

  return () => {
    stopped = true;
    unlisten();
    clearCloudBackoff();
    document.removeEventListener("visibilitychange", onVisible);
    window.removeEventListener("online", onOnline);
    window.removeEventListener("offline", onOffline);
    if (startupTimer !== null) clearTimeout(startupTimer);
    if (lanWakeTimer !== null) clearTimeout(lanWakeTimer);
    if (lanInterval !== null) clearInterval(lanInterval);
  };
}

export interface CloudOfferSummary {
  kind: "webDav" | "s3" | "smb" | "hub";
  label: string;
  endpoint: string;
  bucketOrShare?: string;
  encrypted: boolean;
  alreadyConfigured: boolean;
}

export interface OutgoingCloudOffer {
  peerId: string;
  expiresAt: number;
  repositories: CloudOfferSummary[];
}

export interface IncomingCloudOfferView extends Omit<OutgoingCloudOffer, "peerId"> {
  senderDeviceId: string;
  senderDeviceName: string;
  senderFingerprint: string;
}

export interface CloudOfferImportOutcome {
  importedCount: number;
  updatedCount: number;
  skippedCount: number;
}

export function offerCloudKeys(peerId: string, repoIds: (string | null)[] = [], includeHub = false) {
  return call<OutgoingCloudOffer>("save_sync_lan_offer_cloud_keys", { peerId, repoIds, includeHub },
    { peerId, expiresAt: 0, repositories: [] });
}

export function cloudOfferStatus() {
  return call<OutgoingCloudOffer[]>("save_sync_lan_cloud_offer_status", {}, []);
}

export function cancelCloudOffer(peerId: string | null = null) {
  return call("save_sync_lan_cancel_cloud_offer", { peerId }, null);
}

export function previewCloudOffer(peerId: string) {
  return call<IncomingCloudOfferView | null>("save_sync_lan_preview_cloud_offer", { peerId }, null);
}

/** Accept only the offer returned by the most recent preview for this peer. */
export async function acceptCloudOffer(peerId: string, replacePrimary = false) {
  const result = await call<CloudOfferImportOutcome>("save_sync_lan_accept_cloud_offer",
    { peerId, replacePrimary }, { importedCount: 0, updatedCount: 0, skippedCount: 0 });
  await cloudSync.configurationSaved(true);
  return result;
}

export function declineCloudOffer(peerId: string) {
  return call("save_sync_lan_decline_cloud_offer", { peerId }, null);
}

export type PortablePreferences = Pick<Prefs,
  "skin" | "backdrop" | "immersiveBackground" | "tidyCollage" | "stickerScale" |
  "theme" | "accent" | "blurAdult" | "cardText" | "dimOfflineCards" | "language" |
  "librarySort" | "coverQuality" | "coverFilter" | "coverUpscaleThreshold" |
  "subtitleStyle" | "ankiDeck" | "scale" | "filter" | "dedither" | "displayProfile" |
  "fastForward" | "pauseInBackground" | "showFps">;

export interface PortableGameSettings {
  codepage?: Codepage | null;
  overrides: Partial<GameValues>;
}

/** Game maps use work keys from PortableSyncResult.workKeys. */
export interface PortableSettingsInput {
  global?: Partial<PortablePreferences>;
  games?: Record<string, PortableGameSettings>;
}

export interface PortableField<T> { updatedAt: number; value: T }

export interface PortableSettings {
  global: { [K in keyof PortablePreferences]?: PortableField<PortablePreferences[K]> };
  games: Record<string, PortableField<PortableGameSettings>>;
}

export interface PortableSyncResult {
  syncLibrary: boolean;
  portableSettings: PortableSettings;
  workKeys: Record<string, string>;
  addedGames: number;
  updatedGames: number;
  olderPeers: string[];
  reachableSources: number;
  subtitles: Record<string, SharedSubtitles[]>;
  errors: string[];
}

async function portable(command: string, args: Record<string, unknown>): Promise<PortableSyncResult> {
  const result = await call<PortableSyncResult>(command, args, {
    syncLibrary: true, portableSettings: { global: {}, games: {} }, workKeys: {},
    addedGames: 0, updatedGames: 0, olderPeers: [], reachableSources: 0, subtitles: {}, errors: [],
  });
  if (result.addedGames || result.updatedGames || command === "save_sync_pull_portable") {
    await library.refresh();
  }
  for (const [id, entries] of Object.entries(result.subtitles)) mergeSubtitleSync(id, entries);
  return result;
}

export interface PortableFilePreview {
  gameCount: number;
  newGameCount: number;
  existingGameCount: number;
  coverCount: number;
  settingsCount: number;
  hasSettings: boolean;
  hasSubtitles: boolean;
  exportedAt: number;
}

export function pickRepositoryFolder() {
  return call<string | null>("save_sync_pick_repository_folder", {}, null);
}

export async function exportPortableFile(settings: PortableSettingsInput) {
  await prepareSubtitleSync();
  return call<ExportOutcome | null>("save_sync_export_portable_file", { settings }, null);
}

export function pickPortableFile() {
  return call<string | null>("save_sync_pick_portable_file", {}, null);
}

export function previewPortableFile(path: string) {
  return call<PortableFilePreview>("save_sync_preview_portable_file", { path }, {
    gameCount: 0, newGameCount: 0, existingGameCount: 0, coverCount: 0,
    settingsCount: 0, hasSettings: false, hasSubtitles: false, exportedAt: 0,
  });
}

export function importPortableFile(path: string) {
  return portable("save_sync_import_portable_file", { path });
}

export function portableState() {
  return portable("save_sync_portable_state", {});
}

export async function publishPortable(settings: PortableSettingsInput) {
  await prepareSubtitleSync();
  return portable("save_sync_portable_publish", { settings });
}

export function setLibrarySyncEnabled(enabled: boolean) {
  return call("save_sync_set_library_sync_enabled", { enabled }, null);
}

export function pullPortable(peerId: string | null = null) {
  return portable("save_sync_pull_portable", { peerId });
}
