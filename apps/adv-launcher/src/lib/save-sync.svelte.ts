import { call, inTauri } from "./bridge";
import { mergeSubtitleSync, prepareSubtitleSync, type SharedSubtitles } from "./fake-settings";
import { t } from "./i18n.svelte";
import type { LaunchFingerprint } from "./saves.svelte";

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
  gameId: string;
  workKey: string | null;
  workKeyOverride: string | null;
  lanEnabled: boolean;
  pairedPeerCount: number;
  hasPendingInbox: boolean;
  cloudEnabled: boolean;
  cloudBackendKind: "none" | "webdav" | "s3";
  cloudAutoSyncOnLaunch: boolean;
};

export type CloudBackendConfig =
  | { kind: "none" }
  | {
      kind: "webDav";
      url: string;
      username: string;
      allowInsecureHttp?: boolean;
    }
  | {
      kind: "s3";
      endpoint: string;
      region: string;
      bucket: string;
      prefix?: string;
      accessKeyId: string;
      forcePathStyle?: boolean;
      allowInsecureHttp?: boolean;
    };

export type CloudStatusView = {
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
  clearPassphrase?: boolean;
};

export type CloudTestResult = {
  ok: boolean;
  repoExisted: boolean;
  repoEncrypted: boolean;
  deviceCount: number;
};

export type SyncSource = "lan" | "cloud";

export type ConflictKind = "localVsRemote" | "remoteDivergence";
export type ConflictSide = "local" | "remote";

export type ConflictLocalBranch = {
  revId: string;
  updatedAt: number;
  contentDigest: string;
};

export type ConflictRemoteBranch = {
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
  workKey: string;
  gameId: string;
  localSetId: string;
  syncSetId: string;
  remoteRevId: string;
  remoteDeviceName: string;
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
};

/** Extracts the first conflict from a sync report, if any. */
export function firstSyncConflict(report: GameSyncReport): SyncConflict | null {
  for (const outcome of report.outcomes) {
    if (outcome.action === "conflict") {
      const { action: _action, ...rest } = outcome;
      return rest;
    }
  }
  return null;
}

/** Extracts the first executable compatibility mismatch from a sync report, if any. */
export function firstCompatMismatch(report: GameSyncReport): CompatMismatch | null {
  for (const outcome of report.outcomes) {
    if (outcome.action === "compatForkRequired") {
      const { action: _action, ...rest } = outcome;
      return rest;
    }
  }
  return null;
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
    mockStatus.listening = mockStatus.enabled;
    return;
  }
  await call<void>("save_sync_lan_remove_peer", { deviceId }, undefined);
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

export async function getGameSyncInfo(gameId: string): Promise<GameSyncInfoView> {
  if (!inTauri) {
    const override = mockWorkKeyOverrides[gameId] ?? null;
    const cloudBackendKind =
      mockCloudStatus.backend.kind === "webDav"
        ? "webdav"
        : mockCloudStatus.backend.kind === "s3"
          ? "s3"
          : "none";
    return {
      gameId,
      workKey: previewWorkKey(gameId),
      workKeyOverride: override,
      lanEnabled: mockStatus.enabled,
      pairedPeerCount: mockStatus.peers.length,
      hasPendingInbox: false,
      cloudEnabled: mockCloudStatus.enabled,
      cloudBackendKind,
      cloudAutoSyncOnLaunch: mockCloudStatus.autoSyncOnLaunch,
    };
  }
  return call<GameSyncInfoView>("save_sync_game_info", { gameId }, {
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
// Cloud Sync API wrappers (WebDAV / S3 + default-on E2EE)
// ---------------------------------------------------------------------------

export function sameCloudBackendIdentity(
  a: CloudBackendConfig | undefined,
  b: CloudBackendConfig | undefined,
): boolean {
  if (!a || !b || a.kind !== b.kind) return false;
  if (a.kind === "none" && b.kind === "none") return true;
  if (a.kind === "webDav" && b.kind === "webDav") {
    return (
      a.url.trim().replace(/\/+$/, "") === b.url.trim().replace(/\/+$/, "") &&
      a.username.trim() === b.username.trim()
    );
  }
  if (a.kind === "s3" && b.kind === "s3") {
    return (
      a.endpoint.trim().replace(/\/+$/, "") === b.endpoint.trim().replace(/\/+$/, "") &&
      a.bucket.trim() === b.bucket.trim() &&
      (a.prefix ?? "").trim().replace(/^\/+|\/+$/g, "") ===
        (b.prefix ?? "").trim().replace(/^\/+|\/+$/g, "") &&
      a.accessKeyId.trim() === b.accessKeyId.trim()
    );
  }
  return false;
}

export async function getCloudStatus(): Promise<CloudStatusView> {
  if (!inTauri) return cloneCloudStatus();
  return call<CloudStatusView>("save_sync_cloud_status", {}, mockCloudStatus);
}

export async function configureCloud(config: CloudConfigureInput): Promise<CloudStatusView> {
  if (!inTauri) {
    const same = sameCloudBackendIdentity(mockCloudStatus.backend, config.backend);
    const nextPw =
      config.backend.kind === "webDav"
        ? (config.webdavPassword?.trim() || (same ? mockCloudSecrets.webdavPassword : ""))
        : "";
    const nextSk =
      config.backend.kind === "s3"
        ? (config.s3SecretAccessKey?.trim() || (same ? mockCloudSecrets.s3SecretAccessKey : ""))
        : "";
    const nextPp = config.clearPassphrase
      ? ""
      : (config.passphrase?.trim() || mockCloudSecrets.passphrase);
    if (config.enabled && config.backend.kind !== "none" && config.encrypt && !nextPp) {
      throw new Error("encryption requires a non-empty passphrase");
    }
    mockCloudSecrets = {
      webdavPassword: nextPw,
      s3SecretAccessKey: nextSk,
      passphrase: nextPp,
    };
    mockCloudStatus = {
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
    mockCloudSecrets = { webdavPassword: "", s3SecretAccessKey: "", passphrase: "" };
    mockCloudStatus = {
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

export async function exportCloudPassphrase(): Promise<string | null> {
  if (!inTauri) return mockCloudSecrets.passphrase || null;
  return call<string | null>("save_sync_cloud_export_passphrase", {}, null);
}

export async function exportCloudBundle(protectCode?: string | null): Promise<string> {
  if (!inTauri) {
    if (!mockCloudStatus.enabled || mockCloudStatus.backend.kind === "none") {
      throw new Error("cloud sync is not configured");
    }
    const payload = JSON.stringify({
      v: 2,
      backend: mockCloudStatus.backend,
      encrypt: mockCloudStatus.encrypt,
      autoSyncOnLaunch: mockCloudStatus.autoSyncOnLaunch,
      autoSyncOnExit: mockCloudStatus.autoSyncOnExit,
      webdavPassword: mockCloudSecrets.webdavPassword || undefined,
      s3SecretAccessKey: mockCloudSecrets.s3SecretAccessKey || undefined,
      passphrase: mockCloudStatus.encrypt ? mockCloudSecrets.passphrase || undefined : undefined,
      knownRepoId: mockCloudStatus.knownRepoId ?? undefined,
      _pin: protectCode?.trim() || undefined,
    });
    const prefix = protectCode?.trim() ? "hitode-cloud://v2e#" : "hitode-cloud://v2#";
    return prefix + toBase64Url(payload);
  }
  return call<string>(
    "save_sync_cloud_export_bundle",
    { protectCode: protectCode?.trim() ? protectCode.trim() : null },
    "",
  );
}

export async function importCloudBundle(
  bundle: string,
  protectCode?: string | null,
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
    mockCloudSecrets = {
      webdavPassword: parsed.webdavPassword ?? "",
      s3SecretAccessKey: parsed.s3SecretAccessKey ?? "",
      passphrase: parsed.encrypt ? (parsed.passphrase ?? "") : "",
    };
    mockCloudStatus = {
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
    { bundle, protectCode: protectCode?.trim() ? protectCode.trim() : null },
    mockCloudStatus,
  );
}

export async function testCloudConnection(
  config?: CloudConfigureInput | null,
): Promise<CloudTestResult> {
  if (!inTauri) {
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
    mockCloudStatus.lastSyncedAt = Date.now();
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
  return report;
}

export async function resolveSyncConflictCloud(
  gameId: string,
  conflict: SyncConflict,
  resolution: ConflictResolution,
): Promise<ConflictResolutionResult> {
  if (!inTauri) {
    return {
      mergedRevId: "rev_merged_cloud",
      activeSetId: conflict.localSetId ?? "set_default",
      forkSetIds: [],
    };
  }
  return call<ConflictResolutionResult>(
    "save_sync_resolve_conflict_cloud",
    { gameId, conflict, resolution },
    { mergedRevId: "", activeSetId: "" },
  );
}

export async function resolveSyncCompatCloud(
  gameId: string,
  mismatch: CompatMismatch,
  resolution: CompatResolution,
): Promise<SetSyncOutcome> {
  if (!inTauri) {
    return { action: "upToDate", syncSetId: mismatch.syncSetId, revId: mismatch.remoteRevId };
  }
  return call<SetSyncOutcome>(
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

  async refresh(): Promise<LanStatusView> {
    const view = await getLanStatus();
    this.status = view;
    this.loaded = true;
    return view;
  }

  get peerCount(): number {
    return this.status?.peers.length ?? 0;
  }

  get enabled(): boolean {
    return this.status?.enabled ?? true;
  }
}

class CloudSyncStore {
  status = $state<CloudStatusView | null>(null);
  loaded = $state(false);

  async refresh(): Promise<CloudStatusView> {
    const view = await getCloudStatus();
    this.status = view;
    this.loaded = true;
    return view;
  }

  get enabled(): boolean {
    return this.status?.enabled ?? false;
  }

  get backendLabel(): string {
    const kind = this.status?.backend.kind;
    if (kind === "webDav") return "WebDAV";
    if (kind === "s3") return "S3";
    return "";
  }
}

export const lanSync = new LanSyncStore();
export const cloudSync = new CloudSyncStore();
