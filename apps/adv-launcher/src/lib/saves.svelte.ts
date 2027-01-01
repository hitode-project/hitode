import { call, inTauri } from "./bridge";
import { t, locale } from "./i18n.svelte";
import { library } from "./library.svelte";

export type Anchor = "gameDir" | "userProfile" | "programData" | "programFiles" | "driveCRoot";
export type LocationKind = "directory" | "file";
export type TrackSource = "auto" | "manual";
export type CandidateReason =
  | "largeFile"
  | "largeDirectory"
  | "nonSaveDirectory"
  | "overflowedDirectory"
  | "auxProgram"
  | "gameWrite"
  | "sessionChange"
  | "staticProbe";

export interface TrackedLocation {
  anchor: Anchor;
  path: string;
  kind: LocationKind;
  source: TrackSource;
  enabled: boolean;
  observedFiles: string[];
  lastSeenAt: number;
  writeCount: number;
  sharedSplit: boolean;
}

export interface ResolvedLocationView extends TrackedLocation {
  exists: boolean;
  fileCount: number;
  bytes: number;
  hostPath: string | null;
  canReveal: boolean;
}

export interface TrackedRegistryKey {
  path: string;
  source: TrackSource;
  enabled: boolean;
  lastSeenAt: number;
  sharedConflict: boolean;
}

export interface TrackedCandidate {
  resolvedPath?: string | null;
  existingFiles?: number;
  existingBytes?: number;
  existingTruncated?: boolean;
  anchor: Anchor;
  path: string;
  kind: LocationKind;
  reason: CandidateReason;
  lastSeenAt: number;
}

export interface IgnoredRule {
  anchor: Anchor;
  path: string;
}

export interface SaveProfileView {
  discovery?: "limited" | "incomplete" | "process";
  gameId: string;
  locations: ResolvedLocationView[];
  registryKeys: TrackedRegistryKey[];
  candidates: TrackedCandidate[];
  ignored: IgnoredRule[];
  updatedAt: number;
}

export interface LaunchFingerprint {
  exeName: string;
  exeSha256: string;
  codepage: number;
}

export interface SaveSetSummary {
  setId: string;
  name: string;
  active: boolean;
  compat: LaunchFingerprint | null;
  locationCount: number;
  registryCount: number;
  headRev: string | null;
  backupCount: number;
  createdAt: number;
  updatedAt: number;
}

export interface PendingTransaction {
  txId: string;
  gameId: string;
  op: string;
  rollbackSetId: string;
  rollbackRevId: string;
  targetSetId: string;
  targetRevId: string;
  extraRegRoots: string[];
  managedRegRoots: string[];
  removeScope: RemoveScope;
  removed: [Anchor, string][];
  stagingDir: string;
  createdAt: number;
}

export type RemoveScope = "all" | "overlapping" | "keep";

export interface SaveSetName {
  setId: string;
  name: string;
}

export interface GameSaveSetsBrief {
  activeSetId: string;
  sets: SaveSetName[];
  hasPendingTx: boolean;
  temporaryRevertTo: string | null;
}

export interface GameSaveSetsView {
  gameId: string;
  activeSetId: string;
  temporaryRevertTo: string | null;
  sets: SaveSetSummary[];
  pendingTx: PendingTransaction | null;
  backupBytes: number;
}

export type RevisionKind = "activeHead" | "manual" | "preSwitch" | "preImport" | "preRestore" | "preSync";

export interface SaveRevisionSummary {
  revId: string;
  setId: string;
  kind: RevisionKind;
  pinned: boolean;
  label: string | null;
  createdAt: number;
  fileCount: number;
  registryCount: number;
  totalBytes: number;
}

export interface PruneReport {
  removedRevisions: number;
  removedBlobs: number;
  freedBytes: number;
}

export type ImportSourceKind =
  | "hitodePackage"
  | "externalArchive"
  | "externalDirectory"
  | "externalFiles";
export type AlignmentConfidence = "high" | "medium" | "low" | "needsTarget";
export type ImportMode = "replace" | "merge";

export interface PlannedImportEntry {
  sourceRel: string;
  destAnchor: Anchor;
  destPath: string;
  size: number;
  willOverwrite: boolean;
  existingSize: number | null;
  selected: boolean;
  skipReason?: string;
}

export interface PlannedRegFile {
  sourceRel: string;
  keys: string[];
  rejectedKeys: string[];
  selected: boolean;
}

export interface ImportPlan {
  sourceKind: ImportSourceKind;
  confidence: AlignmentConfidence;
  suggestedMode: ImportMode;
  suggestedSetName?: string;
  packageWorkKey?: string;
  packageGameTitle?: string;
  targetAnchor?: Anchor;
  targetPath?: string;
  targetKind?: LocationKind;
  stripPrefix: string;
  entries: PlannedImportEntry[];
  regFiles: PlannedRegFile[];
  packageRegistryKeys: string[];
  totalSelectedBytes: number;
  warnings: string[];
}

export interface ExecuteImportRequest {
  paths: string[];
  targetSetId: string | null;
  createNewSetName: string | null;
  switchToNewSet: boolean;
  revertAfterRun: boolean;
  mode: ImportMode;
  overrideAnchor: Anchor | null;
  overridePath: string | null;
  overrideKind: LocationKind | null;
  overrideStripPrefix: string | null;
  selectedFiles: string[] | null;
  selectedRegFiles: string[] | null;
  allowEmptyOverwrite: boolean;
}

export interface ImportResult {
  setId: string;
  revId: string;
  backupRevId: string | null;
  filesWritten: number;
  registryEntries: number;
  switched: boolean;
}

export interface LaunchSaveCheckReady {
  kind: "ready";
  setId: string;
  setName: string;
  willSwap: boolean;
}

export interface LaunchSaveCheckNewLaunchVariant {
  kind: "newLaunchVariant";
  currentSetId: string;
  currentSetName: string;
  suggestedName: string;
  fingerprint: LaunchFingerprint;
}

export interface LaunchSaveCheckPendingTxBlocked {
  kind: "pendingTxBlocked";
  tx: PendingTransaction;
}

export type LaunchSaveCheck =
  | LaunchSaveCheckReady
  | LaunchSaveCheckNewLaunchVariant
  | LaunchSaveCheckPendingTxBlocked;

export type RecoveryAction = "rollback" | "retry";

export interface GameSaveOverview {
  gameId: string;
  activeSetId: string;
  activeSetName: string;
  setCount: number;
  backupCount: number;
  bytes: number;
  hasPendingTx: boolean;
  temporaryRevertTo: string | null;
}

export interface OrphanSaveOverview {
  gameId: string;
  setCount: number;
  backupCount: number;
  bytes: number;
}

export interface SaveSetsOverview {
  games: GameSaveOverview[];
  orphans: OrphanSaveOverview[];
  totalBytes: number;
  pendingTxCount: number;
}

export interface ExportOutcome {
  label: string;
  path: string | null;
  bytes: number;
}

export interface BatchExportOutcome {
  count: number;
  bytes: number;
  failed: string[];
  label: string;
  path: string | null;
}

export interface ResolvedPickedLocation {
  anchor: Anchor;
  path: string;
  kind: LocationKind;
}

export function formatSetName(name: string): string {
  return name === "default" ? t("主存档") : name;
}

export function formatRevisionKind(kind: RevisionKind): string {
  switch (kind) {
    case "manual":
      return t("手动备份");
    case "preSwitch":
      return t("切换存档前");
    case "preImport":
      return t("导入存档前");
    case "preRestore":
      return t("还原备份前");
    case "preSync":
      return t("同步覆盖前");
    case "activeHead":
      return t("当前快照");
  }
}

export function formatBackupTitle(rev: SaveRevisionSummary): string {
  // The Windows exit snapshot uses this fixed label on a pre-sync revision.
  if (rev.kind === "preSync" && rev.label === "Automatic backup") return t("自动备份");
  const custom = rev.label?.trim();
  return custom ? custom : formatRevisionKind(rev.kind);
}

export function formatAnchor(anchor: Anchor): string {
  switch (anchor) {
    case "gameDir":
      return t("游戏目录");
    case "userProfile":
      return t("用户目录");
    case "programData":
      return "ProgramData";
    case "programFiles":
      return "Program Files";
    case "driveCRoot":
      return t("C 盘");
  }
}

export function formatCandidateReason(reason: CandidateReason): string {
  switch (reason) {
    case "nonSaveDirectory":
      return t("非存档目录");
    case "auxProgram":
      return t("辅助程序写入");
    case "largeFile":
      return t("较大文件");
    case "largeDirectory":
      return t("较大目录");
    case "overflowedDirectory":
      return t("写入频繁的目录");
    case "gameWrite":
      return t("游戏进程写入");
    case "sessionChange":
      return t("游玩期间发生变化，写入来源未知");
    case "staticProbe":
      return t("扫描发现");
  }
}

export function formatSkipReason(reason: string): string {
  switch (reason) {
    case "blocked_path":
      return t("不能写入程序或游戏资源文件");
    case "target_required":
      return t("需指定目标目录");
    case "readme_or_note":
      return t("说明文档，默认跳过");
    case "macos_metadata":
    case "os_metadata":
      return t("系统附加文件，默认跳过");
    case "non_save_file":
      return t("非存档文件，默认跳过");
    default:
      return reason;
  }
}

export function formatSaveTime(ms: number): string {
  if (!ms) return "";
  const date = new Date(ms);
  const now = new Date();
  const sameDay =
    date.getFullYear() === now.getFullYear() &&
    date.getMonth() === now.getMonth() &&
    date.getDate() === now.getDate();
  const hh = String(date.getHours()).padStart(2, "0");
  const mm = String(date.getMinutes()).padStart(2, "0");
  if (sameDay) return t("今天 {0}", `${hh}:${mm}`);
  const loc = locale() === "ja" ? "ja-JP" : locale() === "en" ? "en-US" : "zh-CN";
  return date.toLocaleDateString(loc, { month: "numeric", day: "numeric" }) + ` ${hh}:${mm}`;
}

export function defaultImportSetName(plan: ImportPlan, paths: string[]): string {
  const hinted = plan.suggestedSetName?.trim();
  if (hinted && hinted !== "default") return hinted;
  if (paths.length === 1) {
    const raw = paths[0] ?? "";
    const leaf = raw.replace(/[\\/]+$/, "").split(/[\\/]/).pop() ?? "";
    const stem = plan.sourceKind === "externalDirectory" ? leaf : leaf.replace(/\.[^.]+$/, "");
    if (stem.trim()) return stem.trim();
  }
  return t("导入存档");
}

interface PreviewGameState {
  activeSetId: string;
  temporaryRevertTo: string | null;
  sets: SaveSetSummary[];
  backups: SaveRevisionSummary[];
  profile: SaveProfileView;
  pendingTx: PendingTransaction | null;
}

const previewGames = new Map<string, PreviewGameState>();
let previewOrphans: OrphanSaveOverview[] = [
  {
    gameId: "removed-game-demo",
    setCount: 2,
    backupCount: 3,
    bytes: 2_400_000,
  },
];
let previewSeq = 100;

function nextPreviewId(prefix: string): string {
  previewSeq += 1;
  return `${prefix}_${previewSeq}`;
}

function getPreviewState(gameId: string): PreviewGameState {
  const existing = previewGames.get(gameId);
  if (existing) return existing;

  const now = Date.now();
  const baseProfile: SaveProfileView = {
    gameId,
    locations: [
      {
        anchor: "gameDir",
        path: "savedata",
        kind: "directory",
        source: "auto",
        enabled: true,
        observedFiles: ["savedata/global.sav", "savedata/slot01.sav"],
        lastSeenAt: now - 3_600_000,
        writeCount: 4,
        sharedSplit: false,
        exists: true,
        fileCount: 3,
        bytes: 1_450_000,
        hostPath: null,
        canReveal: false,
      },
    ],
    registryKeys:
      gameId === "g1"
        ? [
            {
              path: "HKCU\\Software\\Example\\Game1",
              source: "auto",
              enabled: true,
              lastSeenAt: now - 3_600_000,
              sharedConflict: false,
            },
          ]
        : [],
    candidates:
      gameId === "g1"
        ? [
            {
              anchor: "userProfile",
              path: "AppData/Roaming/Example",
              kind: "directory",
              reason: "staticProbe",
              lastSeenAt: now - 7_200_000,
            },
          ]
        : [],
    ignored: gameId === "g1" ? [{ anchor: "gameDir", path: "cache" }] : [],
    updatedAt: now - 3_600_000,
  };

  const zh = locale() === "zh";
  const ja = locale() === "ja";
  const pick = (z: string, e: string, j: string) => (zh ? z : ja ? j : e);

  let state: PreviewGameState;
  if (gameId === "g1") {
    state = {
      activeSetId: "set_main",
      temporaryRevertTo: null,
      sets: [
        {
          setId: "set_main",
          name: "default",
          active: true,
          compat: { exeName: "game.exe", exeSha256: "8a91f3", codepage: 932 },
          locationCount: 1,
          registryCount: 1,
          headRev: "rev_1",
          backupCount: 2,
          createdAt: now - 86_400_000 * 5,
          updatedAt: now - 3_600_000,
        },
        {
          setId: "set_empty",
          name: pick("二周目", "Second playthrough", "2周目"),
          active: false,
          compat: null,
          locationCount: 1,
          registryCount: 0,
          headRev: null,
          backupCount: 0,
          createdAt: now - 86_400_000 * 2,
          updatedAt: now - 86_400_000 * 2,
        },
        {
          setId: "set_locked",
          name: pick("全 CG 路线", "All CGs route", "全CGルート"),
          active: false,
          compat: { exeName: "game.exe", exeSha256: "8a91f3", codepage: 932 },
          locationCount: 1,
          registryCount: 1,
          headRev: "rev_cg",
          backupCount: 1,
          createdAt: now - 86_400_000 * 3,
          updatedAt: now - 86_400_000,
        },
        {
          setId: "set_temp",
          name: pick("临时测试", "Test slot", "テスト"),
          active: false,
          compat: null,
          locationCount: 1,
          registryCount: 0,
          headRev: "rev_tmp",
          backupCount: 1,
          createdAt: now - 86_400_000,
          updatedAt: now - 43_200_000,
        },
      ],
      backups: [
        {
          revId: "rev_1",
          setId: "set_main",
          kind: "manual",
          pinned: true,
          label: pick("第一章前", "Before Chapter 1", "第1章の前"),
          createdAt: now - 3_600_000,
          fileCount: 3,
          registryCount: 1,
          totalBytes: 1_450_000,
        },
        {
          revId: "rev_2",
          setId: "set_main",
          kind: "preSwitch",
          pinned: false,
          label: null,
          createdAt: now - 7_200_000,
          fileCount: 3,
          registryCount: 1,
          totalBytes: 1_420_000,
        },
        {
          revId: "rev_cg",
          setId: "set_locked",
          kind: "manual",
          pinned: true,
          label: pick("全通存档", "100% clear", "コンプリート"),
          createdAt: now - 86_400_000,
          fileCount: 5,
          registryCount: 1,
          totalBytes: 2_100_000,
        },
        {
          revId: "rev_tmp",
          setId: "set_temp",
          kind: "preImport",
          pinned: false,
          label: null,
          createdAt: now - 43_200_000,
          fileCount: 2,
          registryCount: 0,
          totalBytes: 680_000,
        },
      ],
      profile: baseProfile,
      pendingTx: null,
    };
  } else if (gameId === "g2") {
    state = {
      activeSetId: "set_main",
      temporaryRevertTo: null,
      sets: [
        {
          setId: "set_main",
          name: "default",
          active: true,
          compat: { exeName: "Game.exe", exeSha256: "2b44c9", codepage: 932 },
          locationCount: 1,
          registryCount: 0,
          headRev: "rev_g2_1",
          backupCount: 1,
          createdAt: now - 86_400_000 * 3,
          updatedAt: now - 7_200_000,
        },
        {
          setId: "set_alt",
          name: "分支存档",
          active: false,
          compat: null,
          locationCount: 1,
          registryCount: 0,
          headRev: "rev_g2_2",
          backupCount: 1,
          createdAt: now - 86_400_000,
          updatedAt: now - 3_600_000,
        },
      ],
      backups: [
        {
          revId: "rev_g2_1",
          setId: "set_main",
          kind: "manual",
          pinned: true,
          label: null,
          createdAt: now - 7_200_000,
          fileCount: 4,
          registryCount: 0,
          totalBytes: 1_800_000,
        },
        {
          revId: "rev_g2_2",
          setId: "set_alt",
          kind: "preSwitch",
          pinned: false,
          label: null,
          createdAt: now - 3_600_000,
          fileCount: 4,
          registryCount: 0,
          totalBytes: 1_650_000,
        },
      ],
      profile: baseProfile,
      pendingTx: {
        txId: "tx_preview_g2",
        gameId: "g2",
        op: "switch",
        rollbackSetId: "set_main",
        rollbackRevId: "rev_g2_1",
        targetSetId: "set_alt",
        targetRevId: "rev_g2_2",
        extraRegRoots: [],
        managedRegRoots: [],
        removeScope: "all",
        removed: [],
        stagingDir: "",
        createdAt: now - 600_000,
      },
    };
  } else {
    state = {
      activeSetId: "set_main",
      temporaryRevertTo: null,
      sets: [
        {
          setId: "set_main",
          name: "default",
          active: true,
          compat: { exeName: "game.exe", exeSha256: "8a91f3", codepage: 932 },
          locationCount: 1,
          registryCount: 0,
          headRev: "rev_1",
          backupCount: 1,
          createdAt: now - 86_400_000,
          updatedAt: now - 3_600_000,
        },
      ],
      backups: [
        {
          revId: "rev_1",
          setId: "set_main",
          kind: "manual",
          pinned: true,
          label: null,
          createdAt: now - 3_600_000,
          fileCount: 3,
          registryCount: 0,
          totalBytes: 1_450_000,
        },
      ],
      profile: baseProfile,
      pendingTx: null,
    };
  }

  previewGames.set(gameId, state);
  return state;
}

function previewSetsView(gameId: string): GameSaveSetsView {
  const st = getPreviewState(gameId);
  const backupBytes = st.backups.reduce((sum, b) => sum + b.totalBytes, 0);
  return {
    gameId,
    activeSetId: st.activeSetId,
    temporaryRevertTo: st.temporaryRevertTo,
    sets: st.sets.map((s) => ({
      ...s,
      active: s.setId === st.activeSetId,
      backupCount: st.backups.filter((b) => b.setId === s.setId).length,
    })),
    pendingTx: st.pendingTx ? { ...st.pendingTx } : null,
    backupBytes,
  };
}

function cloneProfile(p: SaveProfileView): SaveProfileView {
  return {
    ...p,
    locations: p.locations.map((l) => ({ ...l, observedFiles: [...l.observedFiles] })),
    registryKeys: p.registryKeys.map((r) => ({ ...r })),
    candidates: p.candidates.map((c) => ({ ...c })),
    ignored: p.ignored.map((i) => ({ ...i })),
  };
}

export async function listSaveSets(gameId: string): Promise<GameSaveSetsView> {
  if (!inTauri) return previewSetsView(gameId);
  return call<GameSaveSetsView>("save_sets_list", { gameId }, previewSetsView(gameId));
}

export async function createSaveSet(
  gameId: string,
  name: string,
  cloneFromSetId: string | null,
): Promise<SaveSetSummary> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    const now = Date.now();
    const created: SaveSetSummary = {
      setId: nextPreviewId("set"),
      name,
      active: false,
      compat: null,
      locationCount: cloneFromSetId ? st.profile.locations.length : 0,
      registryCount: cloneFromSetId ? st.profile.registryKeys.length : 0,
      headRev: null,
      backupCount: 0,
      createdAt: now,
      updatedAt: now,
    };
    st.sets.push(created);
    return { ...created };
  }
  return call<SaveSetSummary>(
    "save_set_create",
    { gameId, name, cloneFromSetId },
    {
      setId: `set_${Date.now()}`,
      name,
      active: false,
      compat: null,
      locationCount: cloneFromSetId ? 1 : 0,
      registryCount: 0,
      headRev: null,
      backupCount: 0,
      createdAt: Date.now(),
      updatedAt: Date.now(),
    },
  );
}

export async function renameSaveSet(gameId: string, setId: string, name: string): Promise<void> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    const target = st.sets.find((s) => s.setId === setId);
    if (target) {
      target.name = name;
      target.updatedAt = Date.now();
    }
    return;
  }
  await call<void>("save_set_rename", { gameId, setId, name }, undefined);
}

export async function deleteSaveSet(gameId: string, setId: string): Promise<void> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    if (st.activeSetId === setId) throw new Error("cannot delete the active save set");
    if (st.backups.some((b) => b.setId === setId && b.pinned)) {
      throw new Error("save set has locked backups; unlock them before deleting");
    }
    st.sets = st.sets.filter((s) => s.setId !== setId);
    st.backups = st.backups.filter((b) => b.setId !== setId);
    return;
  }
  await call<void>("save_set_delete", { gameId, setId }, undefined);
}

export async function listSaveSetNames(gameId: string): Promise<GameSaveSetsBrief> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    return {
      activeSetId: st.activeSetId,
      sets: st.sets.map((s) => ({ setId: s.setId, name: s.name })),
      hasPendingTx: !!st.pendingTx,
      temporaryRevertTo: st.temporaryRevertTo,
    };
  }
  return call<GameSaveSetsBrief>(
    "save_sets_brief",
    { gameId },
    {
      activeSetId: "set_main",
      sets: [{ setId: "set_main", name: "default" }],
      hasPendingTx: false,
      temporaryRevertTo: null,
    },
  );
}

/// `allowEmptyTarget` lets an empty target set clear the live save slots;
/// only an explicit "start fresh" choice may pass `true`.
export async function switchSaveSet(
  gameId: string,
  setId: string,
  revertAfterRun: boolean,
  allowEmptyTarget: boolean,
): Promise<boolean> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    const target = st.sets.find((s) => s.setId === setId);
    if (!target) throw new Error(`save set not found: ${setId}`);
    if (target.headRev == null && !allowEmptyTarget) {
      throw new Error("target save set is empty; confirm before clearing current saves");
    }
    const prevId = st.activeSetId;
    if (prevId !== setId) {
      const now = Date.now();
      st.backups.unshift({
        revId: nextPreviewId("rev"),
        setId: prevId,
        kind: "preSwitch",
        pinned: false,
        label: null,
        createdAt: now,
        fileCount: 3,
        registryCount: st.profile.registryKeys.length,
        totalBytes: 1_400_000,
      });
      st.temporaryRevertTo = revertAfterRun ? prevId : null;
      st.activeSetId = setId;
      target.updatedAt = now;
    }
    return true;
  }
  return call<boolean>(
    "save_set_switch",
    { gameId, setId, revertAfterRun, allowEmptyTarget },
    true,
  );
}

export async function bindSaveSetLaunchKey(gameId: string, setId: string): Promise<void> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    const target = st.sets.find((s) => s.setId === setId);
    if (target) {
      target.compat = { exeName: "game.exe", exeSha256: "8a91f3", codepage: 932 };
      target.updatedAt = Date.now();
    }
    return;
  }
  await call<void>("save_set_bind_launch_key", { gameId, setId }, undefined);
}

export async function checkLaunchSaves(gameId: string): Promise<LaunchSaveCheck> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    if (st.pendingTx) {
      return { kind: "pendingTxBlocked", tx: { ...st.pendingTx } };
    }
    const active = st.sets.find((s) => s.setId === st.activeSetId) ?? st.sets[0];
    return {
      kind: "ready",
      setId: active?.setId ?? "set_main",
      setName: active?.name ?? "default",
      willSwap: false,
    };
  }
  return call<LaunchSaveCheck>(
    "game_launch_save_check",
    { gameId },
    { kind: "ready", setId: "set_main", setName: "default", willSwap: false },
  );
}

export async function listBackups(gameId: string, setId?: string | null): Promise<SaveRevisionSummary[]> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    return st.backups
      .filter((b) => !setId || b.setId === setId)
      .map((b) => ({ ...b }));
  }
  return call<SaveRevisionSummary[]>(
    "save_backup_list",
    { gameId, setId: setId ?? null, includeInternal: false },
    [],
  );
}

export async function createBackup(
  gameId: string,
  label: string | null,
  pinned: boolean,
): Promise<SaveRevisionSummary> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    const now = Date.now();
    const rev: SaveRevisionSummary = {
      revId: nextPreviewId("rev"),
      setId: st.activeSetId,
      kind: "manual",
      pinned,
      label,
      createdAt: now,
      fileCount: Math.max(1, st.profile.locations.reduce((n, l) => n + l.fileCount, 0)),
      registryCount: st.profile.registryKeys.filter((r) => r.enabled).length,
      totalBytes: Math.max(256_000, st.profile.locations.reduce((n, l) => n + l.bytes, 0)),
    };
    st.backups.unshift(rev);
    const active = st.sets.find((s) => s.setId === st.activeSetId);
    if (active) {
      active.headRev = rev.revId;
      active.updatedAt = now;
    }
    return { ...rev };
  }
  return call<SaveRevisionSummary>(
    "save_backup_create",
    { gameId, label, pinned },
    {
      revId: `rev_${Date.now()}`,
      setId: "set_main",
      kind: "manual",
      pinned,
      label,
      createdAt: Date.now(),
      fileCount: 3,
      registryCount: 0,
      totalBytes: 1_450_000,
    },
  );
}

export async function pinBackup(
  gameId: string,
  setId: string,
  revId: string,
  pinned: boolean,
): Promise<void> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    const rev = st.backups.find((b) => b.setId === setId && b.revId === revId);
    if (rev) rev.pinned = pinned;
    return;
  }
  await call<void>("save_backup_pin", { gameId, setId, revId, pinned }, undefined);
}

export async function restoreBackup(
  gameId: string,
  setId: string,
  revId: string,
  allowEmptyOverwrite = false,
): Promise<SaveRevisionSummary> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    const now = Date.now();
    const rev: SaveRevisionSummary = {
      revId: nextPreviewId("rev"),
      setId,
      kind: "preRestore",
      pinned: false,
      label: null,
      createdAt: now,
      fileCount: 3,
      registryCount: 0,
      totalBytes: 1_400_000,
    };
    st.backups.unshift(rev);
    const target = st.sets.find((s) => s.setId === setId);
    if (target) target.updatedAt = now;
    return { ...rev };
  }
  return call<SaveRevisionSummary>(
    "save_backup_restore",
    { gameId, setId, revId, allowEmptyOverwrite },
    {
      revId: `rev_${Date.now()}`,
      setId,
      kind: "preRestore",
      pinned: false,
      label: null,
      createdAt: Date.now(),
      fileCount: 3,
      registryCount: 0,
      totalBytes: 1_450_000,
    },
  );
}

export async function deleteBackup(gameId: string, setId: string, revId: string): Promise<void> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    const rev = st.backups.find((b) => b.setId === setId && b.revId === revId);
    if (rev?.pinned) throw new Error("locked backup cannot be deleted");
    st.backups = st.backups.filter((b) => !(b.setId === setId && b.revId === revId));
    return;
  }
  await call<void>("save_backup_delete", { gameId, setId, revId }, undefined);
}

export async function pruneBackups(gameId: string | null): Promise<PruneReport> {
  if (!inTauri) {
    const ids = gameId ? [gameId] : library.games.map((g) => g.id);
    let removedRevisions = 0;
    let freedBytes = 0;
    for (const id of ids) {
      const st = getPreviewState(id);
      const keep: SaveRevisionSummary[] = [];
      for (const b of st.backups) {
        if (!b.pinned && b.kind !== "manual") {
          removedRevisions += 1;
          freedBytes += b.totalBytes;
        } else {
          keep.push(b);
        }
      }
      st.backups = keep;
    }
    return { removedRevisions, removedBlobs: removedRevisions * 2, freedBytes };
  }
  return call<PruneReport>(
    "save_backup_prune",
    { gameId },
    { removedRevisions: 0, removedBlobs: 0, freedBytes: 0 },
  );
}

export async function exportSaveInteractive(
  gameId: string,
  setId: string | null,
  rawZip: boolean,
): Promise<ExportOutcome | null> {
  return call<ExportOutcome | null>(
    "save_export_interactive",
    { gameId, setId, rawZip },
    { label: rawZip ? "saves.zip" : "saves.htsave", path: null, bytes: 1_450_000 },
  );
}

export async function exportSavesBatch(
  gameIds: string[],
  rawZip: boolean,
): Promise<BatchExportOutcome | null> {
  return call<BatchExportOutcome | null>(
    "save_export_batch",
    { gameIds, rawZip },
    {
      count: gameIds.length,
      bytes: gameIds.length * 1_200_000,
      failed: [],
      label: "saves",
      path: null,
    },
  );
}

function pickFailed(error: unknown): never {
  throw String(error) === "folder_access_denied" ? t("系统未授予此文件夹的读取权限。") : error;
}

export interface BatchImportPreview {
  items: {
    path: string;
    packageWorkKey: string | null;
    packageGameTitle: string;
    setName: string;
    fileCount: number;
    totalBytes: number;
    matchedGameId: string | null;
    confidence: "high" | "medium" | "unmatched";
  }[];
  failed: string[];
}

export interface BatchImportItem {
  path: string;
  gameId: string;
  setName?: string | null;
}

export interface BatchImportOutcome {
  imported: number;
  applied: number;
  keptAsSet: number;
  failed: string[];
}

export function pickBatchImports() {
  return call<string[]>("save_import_batch_pick", {}, []);
}

export function previewBatchImports(paths: string[]) {
  return call<BatchImportPreview>("save_import_batch_preview", { paths }, { items: [], failed: [] });
}

export function executeBatchImports(items: BatchImportItem[], overwriteExisting = false) {
  return call<BatchImportOutcome>(
    "save_import_batch_execute",
    { items, overwriteExisting },
    { imported: 0, applied: 0, keptAsSet: 0, failed: [] },
  );
}

export async function pickImportSources(folder: boolean): Promise<string[]> {
  if (!inTauri) {
    return [folder ? "/preview/all_cg_save" : "/preview/all_cg_save.zip"];
  }
  return call<string[]>("save_pick_import_sources", { folder }, []).catch(pickFailed);
}

export async function previewImport(
  gameId: string,
  paths: string[],
  opts?: {
    setId?: string | null;
    overrideAnchor?: Anchor | null;
    overridePath?: string | null;
    overrideKind?: LocationKind | null;
    overrideStripPrefix?: string | null;
  },
): Promise<ImportPlan> {
  if (!inTauri) {
    const first = paths[0] ?? "";
    const isDir = !first.endsWith(".zip") && !first.endsWith(".htsave");
    const targetAnchor: Anchor = opts?.overrideAnchor ?? "gameDir";
    const targetPath = opts?.overridePath ?? "savedata";
    const targetKind: LocationKind = opts?.overrideKind ?? "directory";
    return {
      sourceKind: isDir ? "externalDirectory" : "externalArchive",
      confidence: "high",
      suggestedMode: "replace",
      targetAnchor,
      targetPath,
      targetKind,
      stripPrefix: "",
      entries: [
        {
          sourceRel: "savedata/global.sav",
          destAnchor: targetAnchor,
          destPath: `${targetPath}/global.sav`,
          size: 48_120,
          willOverwrite: true,
          existingSize: 44_000,
          selected: true,
        },
        {
          sourceRel: "savedata/slot01.sav",
          destAnchor: targetAnchor,
          destPath: `${targetPath}/slot01.sav`,
          size: 16_384,
          willOverwrite: false,
          existingSize: null,
          selected: true,
        },
        {
          sourceRel: "README.txt",
          destAnchor: targetAnchor,
          destPath: `${targetPath}/README.txt`,
          size: 1_240,
          willOverwrite: false,
          existingSize: null,
          selected: false,
          skipReason: "readme_or_note",
        },
      ],
      regFiles: [
        {
          sourceRel: "settings.reg",
          keys: ["HKCU\\Software\\Example\\Game1"],
          rejectedKeys: [],
          selected: false,
        },
      ],
      packageRegistryKeys: [],
      totalSelectedBytes: 64_504,
      warnings: [],
    };
  }
  return call<ImportPlan>(
    "save_import_preview",
    {
      gameId,
      paths,
      setId: opts?.setId ?? null,
      overrideAnchor: opts?.overrideAnchor ?? null,
      overridePath: opts?.overridePath ?? null,
      overrideKind: opts?.overrideKind ?? null,
      overrideStripPrefix: opts?.overrideStripPrefix ?? null,
    },
    {
      sourceKind: "externalArchive",
      confidence: "high",
      suggestedMode: "replace",
      targetAnchor: "gameDir",
      targetPath: "savedata",
      targetKind: "directory",
      stripPrefix: "",
      entries: [],
      regFiles: [],
      packageRegistryKeys: [],
      totalSelectedBytes: 0,
      warnings: [],
    },
  );
}

export async function executeImport(
  gameId: string,
  request: ExecuteImportRequest,
): Promise<ImportResult> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    const now = Date.now();
    const prevActive = st.activeSetId;
    let targetSetId = request.targetSetId ?? st.activeSetId;
    const revId = nextPreviewId("rev");
    if (request.createNewSetName) {
      const newSetId = nextPreviewId("set");
      st.sets.push({
        setId: newSetId,
        name: request.createNewSetName,
        active: request.switchToNewSet,
        compat: null,
        locationCount: Math.max(1, st.profile.locations.length),
        registryCount: request.selectedRegFiles?.length ?? 0,
        headRev: revId,
        backupCount: 1,
        createdAt: now,
        updatedAt: now,
      });
      targetSetId = newSetId;
      if (request.switchToNewSet) {
        st.activeSetId = newSetId;
        st.temporaryRevertTo = request.revertAfterRun ? prevActive : null;
      }
    }
    const backupRevId = nextPreviewId("rev");
    st.backups.unshift({
      revId: backupRevId,
      setId: prevActive,
      kind: "preImport",
      pinned: false,
      label: null,
      createdAt: now,
      fileCount: 3,
      registryCount: 0,
      totalBytes: 1_450_000,
    });
    return {
      setId: targetSetId,
      revId,
      backupRevId,
      filesWritten: request.selectedFiles?.length ?? 2,
      registryEntries: request.selectedRegFiles?.length ?? 0,
      switched: targetSetId === st.activeSetId && targetSetId !== prevActive,
    };
  }
  return call<ImportResult>(
    "save_import_execute",
    { gameId, request },
    {
      setId: "set_main",
      revId: "rev_1",
      backupRevId: null,
      filesWritten: 0,
      registryEntries: 0,
      switched: false,
    },
  );
}

export async function getPendingTransactions(gameId?: string | null): Promise<PendingTransaction[]> {
  if (!inTauri) {
    const ids = gameId ? [gameId] : library.games.map((g) => g.id);
    const txs: PendingTransaction[] = [];
    for (const id of ids) {
      const tx = getPreviewState(id).pendingTx;
      if (tx) txs.push({ ...tx });
    }
    return txs;
  }
  return call<PendingTransaction[]>("save_tx_status", { gameId: gameId ?? null }, []);
}

export async function recoverPendingTransaction(
  gameId: string,
  action: RecoveryAction,
): Promise<void> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    if (st.pendingTx && action === "retry") {
      st.activeSetId = st.pendingTx.targetSetId;
    }
    st.pendingTx = null;
    return;
  }
  await call<void>("save_tx_recover", { gameId, action }, undefined);
}

export async function getSaveProfile(gameId: string): Promise<SaveProfileView> {
  if (!inTauri) return cloneProfile(getPreviewState(gameId).profile);
  return call<SaveProfileView>("game_save_profile", { gameId }, cloneProfile(getPreviewState(gameId).profile));
}

export async function pickSaveLocation(gameId: string): Promise<ResolvedPickedLocation | null> {
  if (!inTauri) {
    void gameId;
    return { anchor: "userProfile", path: "Documents/MySaves", kind: "directory" };
  }
  return call<ResolvedPickedLocation | null>("save_pick_location", { gameId }, null).catch(pickFailed);
}

export async function addManualSaveLocation(
  gameId: string,
  anchor: Anchor,
  path: string,
  kind: LocationKind,
): Promise<void> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    const exists = st.profile.locations.some(
      (l) => l.anchor === anchor && l.path.toLowerCase() === path.toLowerCase(),
    );
    if (!exists) {
      st.profile.locations.push({
        anchor,
        path,
        kind,
        source: "manual",
        enabled: true,
        observedFiles: [],
        lastSeenAt: Date.now(),
        writeCount: 0,
        sharedSplit: false,
        exists: true,
        fileCount: 1,
        bytes: 128_000,
        hostPath: null,
        canReveal: false,
      });
    }
    return;
  }
  await call<void>("save_profile_add_manual", { gameId, anchor, path, kind }, undefined);
}

export async function adoptSaveCandidate(
  gameId: string,
  anchor: Anchor,
  path: string,
  kind: LocationKind,
): Promise<void> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    st.profile.candidates = st.profile.candidates.filter(
      (c) => !(c.anchor === anchor && c.path === path),
    );
    await addManualSaveLocation(gameId, anchor, path, kind);
    return;
  }
  await call<void>("save_profile_adopt_candidate", { gameId, anchor, path, kind }, undefined);
}

export async function ignoreSaveLocation(gameId: string, anchor: Anchor, path: string): Promise<void> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    st.profile.locations = st.profile.locations.filter((l) => !(l.anchor === anchor && l.path === path));
    st.profile.candidates = st.profile.candidates.filter((c) => !(c.anchor === anchor && c.path === path));
    if (!st.profile.ignored.some((i) => i.anchor === anchor && i.path === path)) {
      st.profile.ignored.push({ anchor, path });
    }
    return;
  }
  await call<void>("save_profile_ignore", { gameId, anchor, path }, undefined);
}

export async function unignoreSaveLocation(gameId: string, anchor: Anchor, path: string): Promise<void> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    st.profile.ignored = st.profile.ignored.filter((i) => !(i.anchor === anchor && i.path === path));
    return;
  }
  await call<void>("save_profile_unignore", { gameId, anchor, path }, undefined);
}

export async function removeSaveLocation(gameId: string, anchor: Anchor, path: string): Promise<void> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    st.profile.locations = st.profile.locations.filter((l) => !(l.anchor === anchor && l.path === path));
    return;
  }
  await call<void>("save_profile_remove_location", { gameId, anchor, path }, undefined);
}

export async function revealSaveLocation(gameId: string, anchor: Anchor, path: string): Promise<void> {
  if (!inTauri) return;
  await call<void>("reveal_save_location", { gameId, anchor, path }, undefined);
}

export async function toggleSaveRegistryKey(
  gameId: string,
  path: string,
  enabled: boolean,
): Promise<void> {
  if (!inTauri) {
    const st = getPreviewState(gameId);
    const reg = st.profile.registryKeys.find((r) => r.path === path);
    if (reg) reg.enabled = enabled;
    return;
  }
  await call<void>("save_profile_toggle_registry", { gameId, path, enabled }, undefined);
}

class SaveOverviewStore {
  games = $state<GameSaveOverview[]>([]);
  orphans = $state<OrphanSaveOverview[]>([]);
  totalBytes = $state(0);
  pendingTxCount = $state(0);
  measured = $state(false);

  async refresh(): Promise<void> {
    if (!inTauri) {
      const nextGames = library.games.map((g) => {
        const st = getPreviewState(g.id);
        const active = st.sets.find((s) => s.setId === st.activeSetId) ?? st.sets[0];
        const bytes = st.backups.reduce((sum, b) => sum + b.totalBytes, 0);
        return {
          gameId: g.id,
          activeSetId: st.activeSetId,
          activeSetName: active?.name ?? "default",
          setCount: st.sets.length,
          backupCount: st.backups.length,
          bytes,
          hasPendingTx: !!st.pendingTx,
          temporaryRevertTo: st.temporaryRevertTo,
        };
      });
      const nextOrphans = previewOrphans.map((o) => ({ ...o }));
      const totalBytes =
        nextGames.reduce((sum, g) => sum + g.bytes, 0) +
        nextOrphans.reduce((sum, o) => sum + o.bytes, 0);
      const pendingTxCount = nextGames.filter((g) => g.hasPendingTx).length;
      this.games = nextGames;
      this.orphans = nextOrphans;
      this.totalBytes = totalBytes;
      this.pendingTxCount = pendingTxCount;
      this.measured = true;
      return;
    }
    const data = await call<SaveSetsOverview>(
      "save_sets_overview",
      {},
      { games: [], orphans: [], totalBytes: 0, pendingTxCount: 0 },
    );
    this.games = data.games;
    this.orphans = data.orphans;
    this.totalBytes = data.totalBytes;
    this.pendingTxCount = data.pendingTxCount;
    this.measured = true;
  }

  async deleteOrphans(gameId: string | null): Promise<PruneReport> {
    if (!inTauri) {
      const removed = gameId
        ? previewOrphans.filter((o) => o.gameId === gameId)
        : [...previewOrphans];
      previewOrphans = gameId ? previewOrphans.filter((o) => o.gameId !== gameId) : [];
      const removedRevisions = removed.reduce((n, o) => n + o.backupCount, 0);
      const freedBytes = removed.reduce((n, o) => n + o.bytes, 0);
      await this.refresh();
      return { removedRevisions, removedBlobs: removedRevisions * 2, freedBytes };
    }
    const report = await call<PruneReport>(
      "save_orphan_delete",
      { gameId },
      { removedRevisions: 0, removedBlobs: 0, freedBytes: 0 },
    );
    await this.refresh();
    return report;
  }

  async prune(gameId: string | null): Promise<PruneReport> {
    const report = await pruneBackups(gameId);
    await this.refresh();
    return report;
  }
}

export const saveOverview = new SaveOverviewStore();
