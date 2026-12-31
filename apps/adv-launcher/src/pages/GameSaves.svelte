<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import PlaytimeSync from "../components/PlaytimeSync.svelte";
  import WindowsObserver from "../components/WindowsObserver.svelte";
  import { tick } from "svelte";
  import ActionConfirmation, { type Confirmation } from "../components/ActionConfirmation.svelte";
  import { expand, unfold } from "../lib/transitions";
  import { t } from "../lib/i18n.svelte";
  import GameSheetHeader from "../components/GameSheetHeader.svelte";
  import Icon from "../components/Icon.svelte";
  import PhoneSettingsHeader from "../components/PhoneSettingsHeader.svelte";
  import SaveImportSheet from "../components/SaveImportSheet.svelte";
  import SyncConflictPanel from "../components/SyncConflictPanel.svelte";
  import { call, inTauri, onHostEvent } from "../lib/bridge";
  import { isCloudReportConfirmed } from "../lib/save-sync-health";
  import { pendingLocations } from "../lib/save-review";
  import { device } from "../lib/device.svelte";
  import {
    cloudSync,
    overwriteGameCloud,
    saveSetupProblem,
    getGameSyncInfo,
    resolveSyncCompat,
    resolveSyncCompatCloud,
    resolveSyncConflict,
    resolveSyncConflictCloud,
    setGameWorkKey,
    syncGameSources,
    type CompatMismatch,
    type CompatResolution,
    type ConflictResolution,
    type GameSyncInfoView,
    type SyncConflict,
    type SyncSource,
  } from "../lib/save-sync.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { storageSize } from "../lib/storage";
  import {
    addManualSaveLocation,
    adoptSaveCandidate,
    bindSaveSetLaunchKey,
    createBackup,
    createSaveSet,
    deleteBackup,
    deleteSaveSet,
    exportSaveInteractive,
    formatAnchor,
    formatBackupTitle,
    formatCandidateReason,
    formatSaveTime,
    formatSetName,
    getSaveProfile,
    ignoreSaveLocation,
    listBackups,
    listSaveSets,
    pickSaveLocation,
    pinBackup,
    pruneBackups,
    recoverPendingTransaction,
    removeSaveLocation,
    renameSaveSet,
    restoreBackup,
    revealSaveLocation,
    switchSaveSet,
    toggleSaveRegistryKey,
    unignoreSaveLocation,
    type Anchor,
    type GameSaveSetsView,
    type LocationKind,
    type RecoveryAction,
    type ResolvedLocationView,
    type SaveProfileView,
    type SaveRevisionSummary,
  } from "../lib/saves.svelte";
  import { textLang } from "../lib/text-lang";

  let { gameId }: { gameId: string } = $props();

  const game = $derived(library.get(gameId));

  let setsView = $state<GameSaveSetsView | null>(null);
  let backups = $state<SaveRevisionSummary[]>([]);
  let profile = $state<SaveProfileView | null>(null);
  let loading = $state(true);
  let busy = $state(false);
  let error = $state("");
  let status = $state("");

  let importing = $state(false);
  let openSetMenu = $state<string | null>(null);
  let openBackupMenu = $state<string | null>(null);
  let renamingSetId = $state<string | null>(null);
  let renameValue = $state("");

  /// A destructive action waiting for the player's explicit confirmation.
  let pendingConfirm = $state<Confirmation | null>(null);

  let creatingSet = $state(false);
  let newSetName = $state("");

  let creatingBackup = $state(false);
  let backupNote = $state("");
  let showAllBackups = $state(false);

  let locationsOpen = $state(false);
  let addingManualLoc = $state(false);
  let manualAnchor = $state<Anchor>("gameDir");
  let manualPath = $state("");
  let registryPath = $state("");
  let addingRegistry = $state(false);
  let manualKind = $state<LocationKind>("directory");

  let syncInfo = $state<GameSyncInfoView | null>(null);
  let syncInfoFailed = $state(false);
  const visit = nav.visit;
  function focusSync(node: HTMLElement) {
    if (!visit.focusSync) return;
    void tick().then(() => {
      if (!node.isConnected || !visit.focusSync) return;
      visit.focusSync = false;
      node.focus({ preventScroll: true });
      node.scrollIntoView({ block: "start" });
    });
  }
  let syncing = $state(false);
  let conflictSource = $state<SyncSource>("lan");
  let activeConflict = $state<SyncConflict | null>(null);
  let activeCompat = $state<CompatMismatch | null>(null);
  let editingWorkKey = $state(false);
  let workKeyDraft = $state("");

  const ANCHORS: Anchor[] = ["gameDir", "userProfile", "programData", "programFiles", "driveCRoot"];

  const activeSet = $derived(
    setsView?.sets.find((s) => s.setId === setsView?.activeSetId) ?? setsView?.sets[0] ?? null,
  );
  const revertSet = $derived(
    setsView?.temporaryRevertTo
      ? (setsView.sets.find((s) => s.setId === setsView?.temporaryRevertTo) ?? null)
      : null,
  );
  const visibleBackups = $derived(
    backups.filter((b) => showAllBackups || !setsView || b.setId === setsView.activeSetId),
  );
  function canRevealLocation(loc: ResolvedLocationView): boolean {
    if (!inTauri || !loc.canReveal) return false;
    return !(device.platform === "macos" && device.phone);
  }

  const primaryRevealLocation = $derived.by(() => {
    return profile?.locations.find((l) => l.enabled && canRevealLocation(l)) ?? null;
  });
  const pendingCloud = $derived(cloudSync.pendingFor(gameId));

  async function doRevealLocation(loc: ResolvedLocationView) {
    error = "";
    try {
      await revealSaveLocation(gameId, loc.anchor, loc.path);
    } catch (e) {
      error = String(e);
    }
  }

  $effect(() => {
    if (!device.windowsNative) return;
    return onHostEvent<{ gameId: string }>("game_finished", event => {
      if (event.gameId === gameId) void refresh(true);
    });
  });

  async function refresh(showPending = false) {
    const id = gameId;
    error = "";
    try {
      const [sets, revs, prof, sinfo] = await Promise.all([
        listSaveSets(id),
        listBackups(id, null),
        getSaveProfile(id),
        device.saveSync ? getGameSyncInfo(id).catch(() => null) : null,
      ]);
      if (id !== gameId) return;
      setsView = sets;
      backups = revs;
      if (device.windowsNative && prof && (showPending || profile?.gameId !== id)) {
        locationsOpen = pendingLocations(prof) > 0;
      }
      profile = prof;
      syncInfo = sinfo;
      syncInfoFailed = device.saveSync && !sinfo;
    } catch (e) {
      error = String(e);
    } finally {
      loading = false;
    }
  }

  $effect(() => {
    void gameId;
    loading = true;
    importing = false;
    openSetMenu = null;
    openBackupMenu = null;
    pendingConfirm = null;
    activeConflict = null;
    activeCompat = null;
    editingWorkKey = false;
    void refresh();
  });

  async function run(work?: () => Promise<void>, okMessage?: string) {
    if (busy) return;
    busy = true;
    error = "";
    status = "";
    try {
      await work?.();
      await refresh();
      if (okMessage) status = okMessage;
    } catch (e) {
      await showSyncError(e);
    } finally {
      busy = false;
    }
  }

  function setNameById(setId: string): string {
    const found = setsView?.sets.find((s) => s.setId === setId);
    return found ? formatSetName(found.name) : setId;
  }

  async function doSwitch(setId: string, temp: boolean) {
    const targetName = setNameById(setId);
    openSetMenu = null;
    const empty = setsView?.sets.find((s) => s.setId === setId)?.headRev == null;
    const activeHasTracked =
      (activeSet?.locationCount ?? 0) > 0 || (activeSet?.registryCount ?? 0) > 0;
    const act = async () => {
      await run(async () => {
        await switchSaveSet(gameId, setId, temp, empty);
      }, t("已切换至「{0}」", targetName));
    };
    if (empty && activeHasTracked) {
      pendingConfirm = {
        text: t("「{0}」还没有存档，切换后游戏将从头开始。当前存档会先备份。", targetName),
        label: t("存档|切换"),
        act,
      };
      return;
    }
    await act();
  }

  /** Names a few devices and counts the rest. */
  function peerNames(names: string[]): string {
    if (names.length <= 3) return names.join("、");
    return t("{0} 等 {1} 台设备", names.slice(0, 2).join("、"), String(names.length));
  }

  async function showSyncError(e: unknown) {
    const setup = saveSetupProblem(e);
    if (setup) {
      locationsOpen = true;
      await refresh();
    }
    error = setup ?? String(e);
  }

  function confirmOverwriteCloud() {
    if (!syncInfo || busy || syncing || cloudSync.health === "paused") return;
    pendingConfirm = {
      text: t("将本机当前存档作为最新版本覆盖云端，云端旧版本仍保留在历史记录中。"),
      label: t("以本机覆盖云端"),
      act: async () => {
        const id = gameId;
        syncing = true;
        error = "";
        status = "";
        activeConflict = null;
        activeCompat = null;
        try {
          const report = await overwriteGameCloud(id);
          if (gameId !== id) return;
          const conflictOutcome = report.outcomes.find((o) => o.action === "conflict");
          if (conflictOutcome && conflictOutcome.action === "conflict") {
            conflictSource = "cloud";
            activeConflict = conflictOutcome;
            await cloudSync.refreshPending();
            return;
          }
          const compatOutcome = report.outcomes.find((o) => o.action === "compatForkRequired");
          if (compatOutcome && compatOutcome.action === "compatForkRequired") {
            conflictSource = "cloud";
            activeCompat = compatOutcome;
            await cloudSync.refreshPending();
            return;
          }
          const failure = report.outcomes.find((o) => o.action === "skipped");
          await refresh();
          if (gameId !== id) return;
          if (failure) {
            await cloudSync.refreshPending();
            error = t("云同步未完成：{0}", failure.reason);
          } else if (isCloudReportConfirmed(report)) {
            cloudSync.markSynced(id);
            status = t("已用本机存档覆盖云端");
          } else {
            await cloudSync.refreshPending();
            status = t("已用本机存档覆盖云端");
          }
        } catch (e) {
          if (gameId !== id) return;
          const msg = String(e);
          if (msg === "no_local_saves") {
            error = t("没有可上传的本机存档");
          } else {
            await showSyncError(e);
          }
        } finally {
          syncing = false;
        }
      },
    };
  }

  async function syncNow() {
    if (!syncInfo || busy || syncing) return;
    const id = gameId;
    syncing = true;
    error = "";
    status = "";
    activeConflict = null;
    activeCompat = null;
    try {
      const pass = await syncGameSources(id, syncInfo, false, () => gameId === id);
      if (gameId !== id) return;
      if (pass.setup) {
        await showSyncError(pass.setup);
        return;
      }
      if (pass.choice) {
        conflictSource = pass.choice.source;
        activeConflict = pass.choice.conflict;
        activeCompat = pass.choice.compat;
        return;
      }
      await refresh();
      if (gameId !== id) return;
      const messages: string[] = [];
      const lan = pass.lan;
      const skipped = lan?.report.outcomes.find((o) => o.action === "skipped");
      if (pass.lanError || skipped) {
        messages.push(t("局域网同步未完成：{0}", pass.lanError ?? skipped?.reason ?? ""));
      } else if (lan) {
        if (lan.syncedPeers.length) messages.push(t("已与 {0} 同步存档", peerNames(lan.syncedPeers)));
        else if (lan.appliedFromInbox) messages.push(t("已应用局域网收件箱中的新存档"));
        else if (!lan.unreachablePeers.length) messages.push(t("局域网存档已是最新"));
        if (lan.unreachablePeers.length) messages.push(t("附近设备暂时离线：{0}", peerNames(lan.unreachablePeers)));
      }
      const report = pass.cloud;
      const failure = report?.outcomes.find((o) => o.action === "skipped");
      if (pass.cloudError || failure) {
        messages.push(t("云同步未完成：{0}", pass.cloudError ?? failure?.reason ?? ""));
      } else if (report) {
        if (report.outcomes.some((o) => o.action === "pulled" || o.action === "createdLocalSet")) {
          messages.push(t("已获取最新云端存档"));
        } else if (report.headPublished || report.outcomes.some((o) => o.action === "pushed")) {
          messages.push(t("云同步完成"));
        } else {
          messages.push(t("云端存档已是最新"));
        }
      }
      if (pass.cloudError || pass.lanError || failure || skipped) error = messages.join(" · ");
      else status = messages.join(" · ");
    } catch (e) {
      await showSyncError(e);
    } finally {
      syncing = false;
    }
  }

  async function handleResolveConflict(resolution: ConflictResolution) {
    if (!activeConflict) return;
    const target = activeConflict;
    const source = conflictSource;
    await run(async () => {
      if (source === "cloud") {
        const result = await resolveSyncConflictCloud(gameId, target, resolution);
        await cloudSync.afterChoice(gameId, result);
      } else {
        await resolveSyncConflict(gameId, target, resolution);
      }
      activeConflict = null;
    }, t("已解决同步冲突"));
    if (!error && !activeConflict) await syncNow();
  }

  async function handleResolveCompat(resolution: CompatResolution) {
    if (!activeCompat) return;
    const target = activeCompat;
    const source = conflictSource;
    await run(async () => {
      if (source === "cloud") {
        const result = await resolveSyncCompatCloud(gameId, target, resolution);
        await cloudSync.afterChoice(gameId, result);
      } else {
        await resolveSyncCompat(gameId, target, resolution);
      }
      activeCompat = null;
    }, t("已处理版本差异"));
    if (!error && !activeCompat) await syncNow();
  }

  async function saveWorkKey(clear = false) {
    await run(async () => {
      await setGameWorkKey(gameId, clear ? null : workKeyDraft.trim() || null);
      editingWorkKey = false;
    }, clear ? t("已恢复自动作品标识") : t("已更新作品标识"));
  }

  async function doCreateSet() {
    const trimmed = newSetName.trim();
    if (!trimmed) return;
    await run(async () => {
      await createSaveSet(gameId, trimmed, setsView?.activeSetId ?? null);
      creatingSet = false;
      newSetName = "";
    });
  }

  async function doRename(setId: string) {
    const trimmed = renameValue.trim();
    if (!trimmed) return;
    await run(async () => {
      await renameSaveSet(gameId, setId, trimmed);
      renamingSetId = null;
      openSetMenu = null;
    });
  }

  function doDeleteSet(setId: string) {
    openSetMenu = null;
    pendingConfirm = {
      text: t("删除存档集「{0}」及其全部备份？此操作无法撤销。", setNameById(setId)),
      label: t("删除"),
      act: () =>
        run(async () => {
          await deleteSaveSet(gameId, setId);
        }, t("已删除")),
    };
  }

  async function doBindLaunch(setId: string) {
    openSetMenu = null;
    await run(async () => {
      await bindSaveSetLaunchKey(gameId, setId);
    }, t("已绑定当前启动项"));
  }

  async function doExport(setId: string, rawZip: boolean) {
    openSetMenu = null;
    await run(async () => {
      const exported = await exportSaveInteractive(gameId, setId, rawZip);
      if (exported) status = t("已导出 {0}", exported.label);
    });
  }

  async function doCreateBackup() {
    const note = backupNote.trim() || null;
    await run(async () => {
      await createBackup(gameId, note, true);
      creatingBackup = false;
      backupNote = "";
    }, t("已备份"));
  }

  function doPrune() {
    pendingConfirm = {
      text: t("清理多余的自动备份？手动备份和已锁定的备份会保留。"),
      label: t("清理"),
      act: () =>
        run(async () => {
          const report = await pruneBackups(gameId);
          status = report.removedRevisions > 0
            ? t("已清理 {0} 条旧备份", report.removedRevisions)
            : t("没有可清理的旧备份");
        }),
    };
  }

  async function doRestore(rev: SaveRevisionSummary) {
    openBackupMenu = null;
    await run(async () => {
      await restoreBackup(gameId, rev.setId, rev.revId, false);
    }, t("已还原"));
  }

  async function doPin(rev: SaveRevisionSummary) {
    await run(async () => {
      await pinBackup(gameId, rev.setId, rev.revId, !rev.pinned);
    });
  }

  function doDeleteBackup(rev: SaveRevisionSummary) {
    if (busy || rev.pinned) return;
    pendingConfirm = {
      text: t("删除「{0}」中 {1} 的备份（{2}）？此操作无法撤销。", setNameById(rev.setId),
        formatSaveTime(rev.createdAt), storageSize(rev.totalBytes)),
      label: t("删除"),
      act: () => run(async () => {
        openBackupMenu = null;
        await deleteBackup(gameId, rev.setId, rev.revId);
      }, t("已删除")),
    };
  }

  async function doRecover(action: RecoveryAction) {
    await run(async () => {
      await recoverPendingTransaction(gameId, action);
    }, t("已恢复"));
  }

  async function doPickLocation() {
    await run(async () => {
      const picked = await pickSaveLocation(gameId);
      if (!picked) return;
      await addManualSaveLocation(gameId, picked.anchor, picked.path, picked.kind);
    });
  }

  async function doAddManualLocation() {
    const clean = manualPath.trim();
    if (!clean) return;
    await run(async () => {
      await addManualSaveLocation(gameId, manualAnchor, clean, manualKind);
      manualPath = "";
      addingManualLoc = false;
    });
  }
</script>

<svelte:window
  onkeydown={(e) => {
    if (e.key === "Escape" && !e.defaultPrevented && !e.isComposing) {
      e.preventDefault();
      if (!nav.requestBack()) nav.back();
    }
  }}
/>

{#if device.phone}<PhoneSettingsHeader title={game && !importing ? t("存档") : ""} />{/if}
<main class="scroll wrap">
  {#if !game}
    <div class="missing">
      <h1>{t("找不到这个游戏")}</h1>
      <button class="secondary" onclick={() => nav.home()}>{t("返回游戏库")}</button>
    </div>
  {:else if importing && setsView}
    <div class="sheet import-sheet">
      <SaveImportSheet
        {gameId}
        activeSetId={setsView.activeSetId}
        onsetup={showSyncError}
        onclose={() => (importing = false)}
        onimported={async () => {
          status = t("已导入");
          await refresh();
        }}
      />
    </div>
  {:else}
    <div class="sheet" class:game-sheet={!device.phone}>
      {#if !device.phone}
        <GameSheetHeader {game} title={t("存档")} prefix="saves" />
      {/if}

      <div class="body settings-groups section-grid">
        {#if device.phone}
          <div class="phone-title">
            <h1>{t("存档")}</h1>
            <div lang={textLang(game.title)} class="sub ellipsis">{game.title}</div>
          </div>
        {/if}

        {#if error}<p class="alert" role="alert">{error}</p>{/if}
        {#if status}<p class="status" role="status">{status}</p>{/if}
        {#if pendingConfirm}
          <ActionConfirmation request={pendingConfirm} busy={busy || syncing} onclose={() => (pendingConfirm = null)} />
        {/if}

        {#if loading && !setsView}
          <p class="sub">{t("正在处理…")}</p>
        {:else if setsView}
          {#if setsView.pendingTx}
            <div class="notice tx-notice" role="alert">
              <div class="tx-text">
                <strong>{t("上次存档切换未完成")}</strong>
                <span>{t("原存档已安全备份，恢复后即可继续。")}</span>
              </div>
              <div class="tx-actions">
                <button class="primary sm" disabled={busy} onclick={() => void doRecover("rollback")}>
                  {t("回滚原存档")}
                </button>
                <button class="quiet" disabled={busy} onclick={() => void doRecover("retry")}>
                  {t("继续完成")}
                </button>
              </div>
            </div>
          {/if}

          {#if revertSet}
            <div class="notice rev-notice">
              <span>{t("临时使用中，退出后还原「{0}」", formatSetName(revertSet.name))}</span>
              <button class="quiet accent-text" disabled={busy} onclick={() => void doSwitch(revertSet.setId, false)}>
                {t("立即还原")}
              </button>
            </div>
          {/if}

          <div class="section-stack">
            <!-- Save sets -->
            <section class="sec">
              <div class="sec-head">
                <h2>{t("存档集")}</h2>
                <div class="head-acts">
                  <button class="quiet sm" disabled={busy} onclick={() => (creatingSet = !creatingSet)}>
                    {t("新建")}
                  </button>
                  <button class="quiet sm accent-text" disabled={busy} onclick={() => (importing = true)}>
                    {t("导入…")}
                  </button>
                  {#if activeSet}
                    {@const id = activeSet.setId}
                    {@const locked = busy || syncing || !!setsView.pendingTx}
                    <button class="quiet sm" disabled={locked} onclick={() => doExport(id, true)}>{t("导出 ZIP")}</button>
                    <button class="quiet sm" disabled={locked} onclick={() => doExport(id, false)}>{t("导出 .htsave")}</button>
                  {/if}
                </div>
              </div>

              {#if creatingSet}
                <div class="inline-form" transition:expand>
                  <div class="inline-row">
                    <div class="field inline-field">
                      <input
                        type="text"
                        bind:value={newSetName}
                        placeholder={t("名称，如二周目 / 汉化版")}
                        onkeydown={(e) => e.key === "Enter" && void doCreateSet()}
                      />
                    </div>
                    <button class="primary sm" disabled={busy || !newSetName.trim()} onclick={() => void doCreateSet()}>
                      {t("添加")}
                    </button>
                    <button class="quiet sm" onclick={() => (creatingSet = false)}>{t("取消")}</button>
                  </div>
                </div>
              {/if}

              <div class="rows">
                {#each setsView.sets as set (set.setId)}
                  <div class="row-block" transition:unfold>
                    <div class="row">
                      <div class="row-main">
                        <span class="dot" class:on={set.active} aria-hidden="true"></span>
                        <div class="row-text">
                          {#if renamingSetId === set.setId}
                            <div class="inline-row">
                              <div class="field inline-field">
                                <input
                                  type="text"
                                  bind:value={renameValue}
                                  onkeydown={(e) => e.key === "Enter" && void doRename(set.setId)}
                                />
                              </div>
                              <button class="primary sm" disabled={busy || !renameValue.trim()} onclick={() => void doRename(set.setId)}>
                                {t("确认")}
                              </button>
                              <button class="quiet sm" onclick={() => (renamingSetId = null)}>{t("取消")}</button>
                            </div>
                          {:else}
                            <div class="title ellipsis">{formatSetName(set.name)}</div>
                            <div class="meta ellipsis">
                              {#if set.compat}{set.compat.exeName} · {/if}{formatSaveTime(set.updatedAt)}
                            </div>
                          {/if}
                        </div>
                      </div>

                      <div class="row-acts">
                        {#if set.active}
                          <span class="tag">{t("使用中")}</span>
                        {:else}
                          <button class="secondary sm" disabled={busy} onclick={() => void doSwitch(set.setId, false)}>
                            {t("存档|切换")}
                          </button>
                        {/if}
                        <button
                          class="icon-btn sm"
                          aria-label={t("更多操作")}
                          onclick={() => (openSetMenu = openSetMenu === set.setId ? null : set.setId)}
                        >
                          <Icon name="more" size={14} />
                        </button>
                      </div>
                    </div>

                    {#if openSetMenu === set.setId}
                      <div class="sub-acts" transition:expand>
                        {#if !set.active}
                          <button class="chip" disabled={busy} onclick={() => void doSwitch(set.setId, true)}>
                            {t("仅本次游玩")}
                          </button>
                        {/if}
                        {#if set.active && primaryRevealLocation}
                          <button
                            class="chip"
                            onclick={() => {
                              const target = primaryRevealLocation;
                              openSetMenu = null;
                              if (target) void doRevealLocation(target);
                            }}
                          >
                            {t("打开文件夹")}
                          </button>
                        {/if}
                        {#if set.active}
                          <button class="chip" disabled={busy} onclick={() => void doBindLaunch(set.setId)}>
                            {t("绑定当前启动项")}
                          </button>
                        {/if}
                        <button
                          class="chip"
                          onclick={() => {
                            renamingSetId = set.setId;
                            renameValue = set.name === "default" ? "" : set.name;
                            openSetMenu = null;
                          }}
                        >
                          {t("重命名")}
                        </button>
                        <button class="chip" disabled={busy || syncing || !!setsView.pendingTx} onclick={() => void doExport(set.setId, false)}>
                          {t("导出 .htsave")}
                        </button>
                        <button class="chip" disabled={busy || syncing || !!setsView.pendingTx} onclick={() => void doExport(set.setId, true)}>
                          {t("导出 ZIP")}
                        </button>
                        {#if !set.active && setsView.sets.length > 1}
                          <button class="chip danger" disabled={busy || !!setsView.pendingTx || setsView.temporaryRevertTo === set.setId} onclick={() => doDeleteSet(set.setId)}>
                            {t("删除")}
                          </button>
                        {/if}
                      </div>
                    {/if}
                  </div>
                {/each}
              </div>
            </section>

            <!-- Backups -->
            <section class="sec">
              <div class="sec-head">
                <div class="head-left">
                  <h2>
                    {showAllBackups
                      ? t("全部备份")
                      : t("{0}的备份", activeSet ? formatSetName(activeSet.name) : t("主存档"))}
                    {#if setsView.backupBytes > 0} · {storageSize(setsView.backupBytes)}{/if}
                  </h2>
                  {#if setsView.sets.length > 1}
                    <button class="link-btn" onclick={() => (showAllBackups = !showAllBackups)}>
                      {showAllBackups ? t("仅看当前") : t("查看全部")}
                    </button>
                  {/if}
                </div>
                <div class="head-acts">
                  {#if backups.length > 1}
                    <button class="quiet sm" disabled={busy} onclick={() => doPrune()}>{t("清理")}</button>
                  {/if}
                  <button class="quiet sm accent-text" disabled={busy} onclick={() => (creatingBackup = !creatingBackup)}>
                    {t("立即备份")}
                  </button>
                </div>
              </div>

              {#if creatingBackup}
                <div class="inline-form" transition:expand>
                  <div class="inline-row">
                    <div class="field inline-field">
                      <input
                        type="text"
                        bind:value={backupNote}
                        placeholder={t("备份备注（可选）")}
                        onkeydown={(e) => e.key === "Enter" && void doCreateBackup()}
                      />
                    </div>
                    <button class="primary sm" disabled={busy} onclick={() => void doCreateBackup()}>
                      {t("确认")}
                    </button>
                    <button class="quiet sm" onclick={() => (creatingBackup = false)}>{t("取消")}</button>
                  </div>
                </div>
              {/if}

              {#if visibleBackups.length === 0}
                <p class="empty-row">{t("暂无备份")}</p>
              {:else}
                <div class="rows">
                  {#each visibleBackups as rev (rev.revId)}
                    {@const tx = setsView.pendingTx}
                    {@const needed = tx && ((tx.rollbackSetId === rev.setId && tx.rollbackRevId === rev.revId)
                      || (tx.targetSetId === rev.setId && tx.targetRevId === rev.revId))}
                    <div class="row-block" transition:unfold>
                      <div class="row">
                        <div class="row-text">
                          <div class="title ellipsis">
                            {#if showAllBackups}{setNameById(rev.setId)} · {/if}{formatBackupTitle(rev)}{#if rev.pinned} · {t("已锁定")}{/if}
                          </div>
                          <div class="meta tabular">
                            {formatSaveTime(rev.createdAt)} · {t("{0} 个文件", rev.fileCount)} · {storageSize(rev.totalBytes)}
                          </div>
                        </div>
                        <div class="row-acts">
                          <button class="secondary sm" disabled={busy} onclick={() => void doRestore(rev)}>
                            {t("还原")}
                          </button>
                          <button
                            class="icon-btn sm"
                            aria-label={t("更多操作")}
                            onclick={() => (openBackupMenu = openBackupMenu === rev.revId ? null : rev.revId)}
                          >
                            <Icon name="more" size={14} />
                          </button>
                        </div>
                      </div>

                      {#if openBackupMenu === rev.revId}
                        <div class="sub-acts" transition:expand>
                          <button class="chip" disabled={busy} onclick={() => void doPin(rev)}>
                            {rev.pinned ? t("解锁") : t("锁定")}
                          </button>
                          <button
                            class="chip danger"
                            disabled={busy || rev.pinned || !!needed}
                            onclick={() => doDeleteBackup(rev)}
                          >
                            {rev.pinned ? t("解锁后可删除") : t("删除")}
                          </button>
                        </div>
                      {/if}
                    </div>
                  {/each}
                </div>
              {/if}
            </section>
          </div>

          <div class="section-stack">
            <!-- Cross-device sync -->
            {#if syncInfo}
              {@const hasLan = syncInfo.lanEnabled && (syncInfo.pairedPeerCount > 0 || syncInfo.hasPendingInbox)}
              {@const hasCloud = syncInfo.cloudEnabled}
              {@const syncHint = (hasLan || hasCloud) && !syncInfo.workKey
                ? t("关联作品或手动指定作品标识后可跨设备同步。") : undefined}
              <section class="sec">
                <div class="sec-head">
                  <div class="head-left">
                    <h2 class="sync-heading" tabindex="-1" {@attach focusSync}>{t("跨设备同步")}</h2>
                    {#if pendingCloud}
                      <span
                        class="sync-pending-tag"
                        class:danger={pendingCloud.reason === "auth" || pendingCloud.reason === "conflict"}
                      >
                        <span
                          class="pending-dot"
                          class:danger={pendingCloud.reason === "auth" || pendingCloud.reason === "conflict"}
                          aria-hidden="true"
                        ></span>
                        <span>{t("待上传")}</span>
                      </span>
                    {/if}
                  </div>
                  <div class="head-acts">
                    {#if hasLan || hasCloud}
                      <button
                        class="quiet sm accent-text"
                        disabled={busy || syncing || !syncInfo.workKey}
                        title={syncHint}
                        aria-describedby={syncHint ? "sync-work-key-hint" : undefined}
                        onclick={() => void syncNow()}
                      >
                        {syncing ? t("正在同步…") : t("立即同步")}
                      </button>
                    {/if}
                    {#if hasCloud}
                      <button
                        class="quiet sm"
                        disabled={busy || syncing || !syncInfo.workKey || cloudSync.health === "paused"}
                        title={syncHint}
                        onclick={confirmOverwriteCloud}
                      >
                        {t("以本机覆盖云端")}
                      </button>
                      <button class="quiet sm" disabled={busy || syncing}
                        onclick={() => nav.go({ name: "save-sync" }, { browseCloud: true })}>{t("浏览云端存档…")}</button>
                    {/if}
                    {#if !hasLan && !hasCloud}
                      <button class="quiet sm" onclick={() => nav.go({ name: "save-sync" })}>
                        {t("去配置同步…")}
                      </button>
                    {/if}
                  </div>
                </div>

                {#if syncHint}<p class="meta" id="sync-work-key-hint">{syncHint}</p>{/if}
                {#key syncInfo}
                  <PlaytimeSync {game} inSaves disabled={busy || syncing} />
                {/key}
                <div class="rows">
                  <div class="row-block">
                    <div class="row">
                      <div class="row-text">
                        <div class="title">{t("跨设备作品标识")}</div>
                        <div class="meta" class:mono={syncInfo.workKey}>
                          {#if syncInfo.workKey}
                            {syncInfo.workKey}{#if syncInfo.workKeyOverride} · {t("手动指定")}{/if}
                          {:else}
                            {syncHint ? t("未识别") : t("未识别（关联作品或手动指定后可跨设备对齐）")}
                          {/if}
                        </div>
                      </div>
                      <div class="row-acts">
                        <button
                          class="quiet sm"
                          disabled={busy || syncing}
                          onclick={() => {
                            workKeyDraft = syncInfo?.workKeyOverride ?? syncInfo?.workKey ?? "";
                            editingWorkKey = !editingWorkKey;
                          }}
                        >
                          {editingWorkKey ? t("取消") : t("修改")}
                        </button>
                      </div>
                    </div>
                    {#if editingWorkKey}
                      <div class="inline-form" transition:expand>
                        <div class="inline-row">
                          <div class="field inline-field">
                            <input
                              type="text"
                              class="mono"
                              bind:value={workKeyDraft}
                              placeholder="vndb:v12345"
                              onkeydown={(e) => e.key === "Enter" && void saveWorkKey(false)}
                            />
                          </div>
                          <button class="primary sm" disabled={busy} onclick={() => void saveWorkKey(false)}>
                            {t("保存")}
                          </button>
                          {#if syncInfo.workKeyOverride}
                            <button class="quiet sm" disabled={busy} onclick={() => void saveWorkKey(true)}>
                              {t("恢复自动")}
                            </button>
                          {/if}
                        </div>
                      </div>
                    {/if}
                  </div>
                </div>

                {#if activeConflict || activeCompat}
                  <SyncConflictPanel
                    conflict={activeConflict}
                    compat={activeCompat}
                    busy={busy}
                    error={error}
                    onResolveConflict={handleResolveConflict}
                    onResolveCompat={handleResolveCompat}
                    onCancel={() => {
                      activeConflict = null;
                      activeCompat = null;
                    }}
                  />
                {/if}
              </section>
            {:else if syncInfoFailed}
              <section class="sec">
                <h2 class="sync-heading" tabindex="-1" {@attach focusSync}>{t("跨设备同步")}</h2>
                <p role="alert">{t("无法读取同步设置。")}</p>
                <button class="quiet sm accent-text" disabled={busy || syncing} onclick={() => run()}>{t("重试")}</button>
              </section>
            {/if}

            <!-- Tracked locations -->
            {#if profile}
              {@const pending = device.windowsNative ? pendingLocations(profile) : 0}
              {@const totalTracked = profile.locations.filter(loc => !device.windowsNative || loc.enabled).length + profile.registryKeys.filter(key => !device.windowsNative || key.enabled).length}
              <section class="sec loc-sec">
                <button class="fold-head" aria-expanded={locationsOpen} onclick={() => (locationsOpen = !locationsOpen)}>
                  <span>{t("追踪位置")}</span>
                  <span class="meta">
                    {totalTracked}{#if pending}{" · "}{t("待确认 {0} 项", pending)}{/if} {locationsOpen ? "▴" : "▾"}
                  </span>
                </button>

                {#if profile.discovery === "incomplete"}
                  <p class="meta" role="status">{t("上次存档探测不完整，请检查追踪位置。")}</p>
                {:else if profile.discovery === "limited"}
                  <p class="meta">{t("上次仅观察到文件变化，新增位置需确认。")}</p>
                {:else if profile.discovery === "process"}
                  <p class="meta">{t("已使用 ETW 追踪游戏进程。已识别的存档会自动备份。")}</p>
                {/if}
                {#if device.windowsNative && profile.discovery !== "process"}
                  <WindowsObserver disabled={busy || syncing} />
                {/if}
                {#if locationsOpen}
                  <div class="loc-body" transition:expand>
                    <div class="loc-toolbar">
                      <button class="chip" disabled={busy} onclick={() => void doPickLocation()}>
                        {t("选择文件夹…")}
                      </button>
                      <button class="chip" disabled={busy} onclick={() => (addingManualLoc = !addingManualLoc)}>
                        {t("手动输入路径")}
                      </button>
                      {#if device.windowsNative}
                        <button class="chip" disabled={busy} onclick={() => (addingRegistry = !addingRegistry)}>{t("添加注册表项")}</button>
                      {/if}
                    </div>

                    {#if device.windowsNative && addingRegistry}
                      <div class="inline-form" transition:expand>
                        <div class="inline-row">
                          <div class="field inline-field">
                            <input type="text" bind:value={registryPath} aria-label={t("游戏专用注册表项")}
                              placeholder="HKCU\Software\Vendor\Game" spellcheck="false" />
                          </div>
                          <button class="primary sm" disabled={busy || !registryPath.trim()} onclick={() => void run(async () => {
                            await call("save_profile_add_registry", { gameId, path: registryPath.trim() }, null);
                            registryPath = "";
                            addingRegistry = false;
                          })}>{t("添加")}</button>
                        </div>
                        <p class="meta">{t("仅选择本作专用项。备份和恢复会包含其子项。")}</p>
                      </div>
                    {/if}
                    {#if addingManualLoc}
                      <div class="inline-form" transition:expand>
                        <div class="inline-row">
                          <label class="select-box">
                            <span>{formatAnchor(manualAnchor)}</span>
                            <Icon name="chevron-down" size={12} stroke={1.6} />
                            <select bind:value={manualAnchor} aria-label={t("追踪位置")}>
                              {#each ANCHORS.filter(a => !device.windowsNative || (a !== "driveCRoot" && a !== "programFiles")) as a (a)}
                                <option value={a}>{formatAnchor(a)}</option>
                              {/each}
                            </select>
                          </label>
                          {#if device.windowsNative}
                            <label class="select-box">
                              <span>{t(manualKind === "directory" ? "文件夹" : "文件")}</span>
                              <Icon name="chevron-down" size={12} stroke={1.6} />
                              <select bind:value={manualKind} aria-label={t("类型")}>
                                <option value="directory">{t("文件夹")}</option>
                                <option value="file">{t("文件")}</option>
                              </select>
                            </label>
                          {/if}
                          <div class="field inline-field">
                            <input
                              type="text"
                              bind:value={manualPath}
                              placeholder={t("相对路径，如 savedata")}
                              onkeydown={(e) => e.key === "Enter" && void doAddManualLocation()}
                            />
                          </div>
                          <button class="primary sm" disabled={busy || !manualPath.trim()} onclick={() => void doAddManualLocation()}>
                            {t("添加")}
                          </button>
                        </div>
                      </div>
                    {/if}

                    {#if profile.locations.length === 0 && profile.registryKeys.length === 0}
                      <p class="empty-row">{t("暂无已追踪位置")}</p>
                    {:else}
                      <div class="rows">
                        {#each profile.locations as loc (`${loc.anchor}:${loc.path}`)}
                          <div class="row compact" transition:unfold>
                            <div class="row-text">
                              <div class="mono save-path">{formatAnchor(loc.anchor)} / {loc.path}</div>
                              <div class="meta tabular">
                                {t("{0} 个文件", loc.fileCount)} · {storageSize(loc.bytes)}
                              </div>
                            </div>
                            <div class="row-acts">
                              {#if canRevealLocation(loc)}
                                <button class="quiet sm accent-text" onclick={() => void doRevealLocation(loc)}>
                                  {t("打开")}
                                </button>
                              {/if}
                              <button
                                class="quiet sm danger-text"
                                disabled={busy}
                                onclick={() => void run(() => (device.windowsNative ? ignoreSaveLocation : removeSaveLocation)(gameId, loc.anchor, loc.path))}
                              >
                                {t(device.windowsNative ? "忽略" : "移除")}
                              </button>
                            </div>
                          </div>
                        {/each}

                        {#each profile.registryKeys as reg (reg.path)}
                          <div class="row compact">
                            <div class="row-text">
                              <div class="mono save-path">{reg.path}</div>
                              <div class="meta">
                                {reg.sharedConflict ? t("跨游戏冲突（已隔离）") : t("注册表")}
                              </div>
                            </div>
                            <SettingsSwitch
                              touch={device.touch || device.phone}
                              label={reg.path}
                              checked={reg.enabled && !reg.sharedConflict}
                              disabled={busy || reg.sharedConflict}
                              onchange={checked => void run(() => toggleSaveRegistryKey(gameId, reg.path, checked))}
                            />
                          </div>
                        {/each}
                      </div>
                    {/if}

                    {#if profile.candidates.length}
                      <div class="sub-group">
                        {#each profile.candidates as cand (`${cand.anchor}:${cand.path}`)}
                          <div class="row compact" transition:unfold>
                            <div class="row-text">
                              <div class="mono save-path muted-path">{formatAnchor(cand.anchor)} / {cand.path}</div>
                              <div class="meta">{formatCandidateReason(cand.reason)}</div>
                              {#if device.windowsNative}
                                <div class="mono save-path">{displayWinPath(cand.resolvedPath ?? "") || t("此电脑无法定位此路径。")}</div>
                                {#if cand.existingFiles}
                                  <div class="meta tabular">
                                    {cand.existingTruncated ? "≥ " : ""}{t("{0} 个文件", cand.existingFiles)} · {storageSize(cand.existingBytes ?? 0)}
                                  </div>
                                {/if}
                              {/if}
                            </div>
                            <div class="row-acts">
                              <button
                                class="quiet sm accent-text"
                                disabled={busy || (device.windowsNative && !cand.resolvedPath)}
                                onclick={() => void run(() => adoptSaveCandidate(gameId, cand.anchor, cand.path, cand.kind))}
                              >
                                {t("追踪")}
                              </button>
                              <button
                                class="quiet sm"
                                disabled={busy}
                                onclick={() => void run(() => ignoreSaveLocation(gameId, cand.anchor, cand.path))}
                              >
                                {t("忽略")}
                              </button>
                            </div>
                          </div>
                        {/each}
                      </div>
                    {/if}

                    {#if profile.ignored.length}
                      <div class="sub-group">
                        {#each profile.ignored as rule (`${rule.anchor}:${rule.path}`)}
                          <div class="row compact" transition:unfold>
                            <div class="row-text">
                              <div class="mono save-path muted-path">{formatAnchor(rule.anchor)} / {rule.path}</div>
                              <div class="meta">{t("已忽略")}</div>
                            </div>
                            <button
                              class="quiet sm"
                              disabled={busy}
                              onclick={() => void run(() => unignoreSaveLocation(gameId, rule.anchor, rule.path))}
                            >
                              {t("取消忽略")}
                            </button>
                          </div>
                        {/each}
                      </div>
                    {/if}
                  </div>
                {/if}
              </section>
            {/if}
          </div>
        {/if}
      </div>
    </div>
  {/if}
</main>

<style>
  .sync-heading { scroll-margin-top: 24px; }
  .wrap {
    flex: 1 1 0;
    min-height: 0;
    overflow: auto;
    padding: 24px 20px calc(32px + var(--safe-bottom));
    box-sizing: border-box;
  }
  :global(:root[data-panels="cards"]) .wrap:has(> .game-sheet) { padding: 0; }
  :global(:root[data-device="phone"]) .wrap {
    padding: 0 0 calc(24px + var(--safe-bottom));
  }
  .sheet {
    max-width: 600px;
    margin: 0 auto;
    background: var(--panel);
    border: 1px solid var(--line);
    border-radius: 16px;
    overflow: hidden;
  }
  :global(:root[data-device="phone"]) .sheet {
    max-width: none;
    background: transparent;
    border: 0;
    border-radius: 0;
  }
  .phone-title {
    margin-bottom: 4px;
  }
  h1 {
    margin: 0;
    font-size: 17px;
    font-weight: 600;
  }
  .sub {
    font-size: 12px;
    color: var(--fg3);
  }
  .body {
    padding: 20px 24px 24px;
    display: flex;
    flex-direction: column;
    gap: 24px;
  }
  :global(:root[data-device="phone"]) .body {
    padding: 8px 18px 20px;
  }
  .alert,
  .status {
    margin: 0;
    padding: 10px 12px;
    border-radius: 10px;
    background: var(--field);
    font-size: 13px;
  }
  .alert {
    color: var(--danger);
  }
  .status {
    color: var(--fg2);
  }
  .tx-notice {
    flex-direction: column;
    gap: 10px;
  }
  .tx-text {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .tx-text span {
    color: var(--fg2);
    font-size: 12px;
  }
  .tx-actions {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .rev-notice {
    align-items: center;
    justify-content: space-between;
  }
  .sec {
    display: flex;
    flex-direction: column;
  }
  .sec-head {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    column-gap: 10px;
    row-gap: 6px;
    margin-bottom: 4px;
  }
  .head-left,
  .head-acts {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .head-left {
    flex-wrap: wrap;
    row-gap: 3px;
    min-width: 0;
  }
  .head-acts {
    flex-wrap: wrap;
    justify-content: flex-end;
    margin-left: auto;
  }
  :global(:root[data-device="phone"]) .sec-head {
    align-items: flex-start;
  }
  :global(:root[data-device="phone"]) .head-acts {
    justify-content: flex-start;
    margin-left: 0;
  }
  h2 {
    margin: 0;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
    white-space: nowrap;
  }
  .link-btn {
    all: unset;
    font-size: 12px;
    color: var(--fg3);
    text-decoration: underline;
    text-underline-offset: 2px;
    white-space: nowrap;
    cursor: pointer;
  }
  .link-btn:hover {
    color: var(--fg);
  }
  .link-btn:focus-visible,
  .chip:focus-visible,
  .fold-head:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .inline-form {
    padding: 10px 0 12px;
    border-bottom: 1px solid var(--line);
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .inline-row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: var(--inline-gap);
  }
  .inline-field {
    flex: 1 1 10rem;
    min-width: 0;
    height: 32px;
    padding: 0 10px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--pop);
    transition: border-color var(--motion-fast) ease, box-shadow var(--motion-fast) ease;
  }
  .inline-field:focus-within {
    border-color: var(--accent);
    box-shadow: 0 0 0 2px color-mix(in srgb, var(--accent) 18%, transparent);
  }
  .inline-field input {
    line-height: 1.4;
    color: var(--fg);
  }
  .select-box {
    position: relative;
    display: inline-flex;
    align-items: center;
    gap: 5px;
    flex: 0 0 auto;
    height: 32px;
    padding: 0 8px 0 10px;
    border: 1px solid var(--line);
    border-radius: 8px;
    background: var(--pop);
    color: var(--fg);
    font-size: 13px;
    white-space: nowrap;
    cursor: pointer;
    box-sizing: border-box;
    transition: border-color var(--motion-fast) ease, background-color var(--motion-fast) ease;
  }
  .select-box :global(svg) {
    color: var(--fg3);
    flex: 0 0 auto;
  }
  .select-box:hover {
    background: var(--hover);
  }
  .select-box:has(select:focus-visible) {
    border-color: var(--accent);
    box-shadow: 0 0 0 2px color-mix(in srgb, var(--accent) 18%, transparent);
  }
  .select-box select {
    position: absolute;
    inset: 0;
    opacity: 0;
    cursor: pointer;
  }
  .rows {
    display: flex;
    flex-direction: column;
  }
  .row-block {
    border-bottom: 1px solid var(--line);
  }
  .row-block:last-child {
    border-bottom: 0;
  }
  .row {
    min-height: var(--row-height);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 6px 0;
  }
  .row.compact {
    min-height: var(--row-height-sm);
    border-bottom: 1px solid var(--line);
  }
  .row.compact:last-child {
    border-bottom: 0;
  }
  .row-main {
    display: flex;
    align-items: center;
    gap: 10px;
    min-width: 0;
    flex: 1;
  }
  .dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: var(--line);
    flex: 0 0 auto;
  }
  .dot.on {
    background: var(--accent);
  }
  .row-text {
    min-width: 0;
    flex: 1;
  }
  .title {
    font-size: 14px;
    font-weight: 500;
    color: var(--fg);
  }
  .meta {
    font-size: 12px;
    color: var(--fg3);
    margin-top: 2px;
  }
  .tabular {
    font-variant-numeric: tabular-nums;
  }
  .row-acts {
    display: flex;
    align-items: center;
    gap: 4px;
    flex: 0 0 auto;
  }
  .tag {
    font-size: 12px;
    color: var(--fg3);
    padding: 0 6px;
  }
  .sync-pending-tag {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    font-size: 12px;
    color: var(--warn);
    white-space: nowrap;
  }
  .sync-pending-tag.danger {
    color: var(--danger);
  }
  .pending-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--warn);
    flex: 0 0 auto;
  }
  .pending-dot.danger {
    background: var(--danger);
  }
  .sub-acts {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
    padding: 0 0 12px 18px;
  }
  .chip {
    all: unset;
    box-sizing: border-box;
    height: 28px;
    padding: 0 11px;
    border-radius: 14px;
    background: var(--field);
    color: var(--fg2);
    font-size: 12px;
    cursor: pointer;
    display: inline-flex;
    align-items: center;
  }
  .chip:hover:not(:disabled) {
    background: var(--sel);
    color: var(--fg);
  }
  .chip.danger {
    color: var(--danger);
  }
  .chip:disabled {
    opacity: 0.45;
    cursor: default;
  }
  .primary.sm,
  .secondary.sm {
    min-height: var(--action-height-sm);
    height: auto;
    padding: 4px var(--action-padding);
    border-radius: var(--radius-pill);
    font-size: var(--text-caption);
    line-height: 1.25;
    text-align: center;
    white-space: normal;
  }
  .inline-row .primary.sm,
  .inline-row .quiet.sm {
    min-height: var(--action-height);
  }
  .quiet.sm {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    box-sizing: border-box;
    min-height: var(--action-height-sm);
    height: auto;
    padding: 4px var(--action-padding);
    border-radius: var(--radius-pill);
    font-size: var(--text-caption);
    line-height: 1.25;
    text-align: center;
    white-space: normal;
  }
  .icon-btn.sm {
    width: 28px;
    height: 28px;
  }
  .accent-text {
    color: var(--accent);
    font-weight: 500;
  }
  .danger-text {
    color: var(--danger);
  }
  .empty-row {
    margin: 8px 0 0;
    font-size: 13px;
    color: var(--fg3);
  }
  .loc-sec {
    border-top: 1px solid var(--line);
    padding-top: 14px;
  }
  .fold-head {
    all: unset;
    display: flex;
    align-items: center;
    justify-content: space-between;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
    cursor: pointer;
  }
  .fold-head:hover {
    color: var(--fg);
  }
  .loc-body {
    margin-top: 12px;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .loc-toolbar {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }
  .save-path { overflow-wrap: anywhere; white-space: normal; }
  .muted-path {
    color: var(--fg3);
  }
  .sub-group {
    border-top: 1px solid var(--line);
    padding-top: 4px;
  }
  .ellipsis {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .missing {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 12px;
    padding: 48px 24px;
  }
</style>
