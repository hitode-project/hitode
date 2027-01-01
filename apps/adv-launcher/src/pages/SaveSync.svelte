<script lang="ts">
  import Icon from "../components/Icon.svelte";
  import { browseDefault } from "../lib/save-sync-health";
  import CloudOfferInbox from "../components/CloudOfferInbox.svelte";
  import CloudPanel from "../components/CloudPanel.svelte";
  import PortableSettings from "../components/PortableSettings.svelte";
  import SharedLibrary from "../components/SharedLibrary.svelte";
  import LibraryGrants from "../components/LibraryGrants.svelte";
  import SendGamePanel from "../components/SendGamePanel.svelte";
  import SubtitleSyncSetting from "../components/SubtitleSyncSetting.svelte";
  import PlaytimeSync from "../components/PlaytimeSync.svelte";
  import ActionConfirmation, { type Confirmation } from "../components/ActionConfirmation.svelte";
  import { unfold } from "../lib/transitions";
  import { onMount, tick } from "svelte";
  import Subpage from "../components/Subpage.svelte";
  import LanPairingPanel from "../components/LanPairingPanel.svelte";
  import CloudBrowsePanel from "../components/CloudBrowsePanel.svelte";
  import CloudRepositoryEditor from "../components/CloudRepositoryEditor.svelte";
  import CloudTransferPanel from "../components/CloudTransferPanel.svelte";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { formatSaveTime } from "../lib/saves.svelte";
  import { call } from "../lib/bridge";
  import { revealControl } from "../lib/reduced-motion";
  import {
    cancelCloudOffer, cloudOfferStatus, offerCloudKeys, type OutgoingCloudOffer,
    clearCloudConfig, cloudSync, configureCloud, exportCloudPassphrase,
    cloudService, labelFor, formatPlatform, hasRetryablePending, lanSync,
    removeLanPeer, removeRepository, renameSyncDevice, setHubAccess, setRepositoryPaused,
    testCloudConnection, testRepository,
    type CloudHealthStatus, type CloudStatusView,
  } from "../lib/save-sync.svelte";

  const onboarding = nav.visit.onboarding;
  const statusView = $derived(lanSync.status);
  const cloudView = $derived(cloudSync.status);
  const repositories = $derived(cloudSync.repositories);
  let expanded = $state(false);
  let loading = $state(true);
  let busy = $state(false);
  let error = $state("");
  let notice = $state("");

  let editingName = $state(false);
  let nameDraft = $state("");
  let startup = $state<boolean>();
  const room = $derived(repositories.length < 7);
  let pendingConfirm = $state<Confirmation | null>(null);

  type Row = { id: string | null; status: CloudStatusView; error?: string | null };
  type Panel =
    | { kind: "browse"; target: { id: string | null; title: string; needsPassphrase: boolean } | null }
    | { kind: "edit"; id: string | null }
    | { kind: "add" }
    | { kind: "export"; id: string | null; title: string }
    | { kind: "import" };

  const rows = $derived<Row[]>([
    ...(cloudView?.enabled || cloudView?.error ? [{ id: null, status: cloudView, error: cloudView.error ?? null }] : []),
    ...repositories,
  ]);
  const hosting = $derived(device.windowsNative && rows.some(row => row.status.enabled && localHub(row)));
  const transferable = $derived(rows.filter(row => row.status.enabled && !row.error &&
    (["smb", "webDav", "s3"].includes(row.status.backend.kind) || localHub(row))));
  function localHub({ status }: Row) {
    return status.backend.kind === "hub" && !status.backend.peer;
  }
  const includeHub = $derived(transferable.some(row => localHub(row) && selected.includes(row.id)));
  const sources = $derived(rows.filter(({ status, error }) =>
    status.enabled && status.encrypt && status.hasPassphrase && !error
  ).map(({ id, status }) => ({ slot: id ?? "primary", label: labelFor(status.backend) })));

  let mounted = true;
  let revealed = $state.raw<{ row: Row; value: string } | null>(null);
  $effect(() => {
    const current = revealed?.row;
    if (current && !rows.some(r => r.id === current.id && r.status === current.status)) revealed = null;
  });

  async function reveal(row: Row, button: HTMLButtonElement) {
    if (revealed?.row.id === row.id) {
      revealed = null;
      return;
    }
    await run(async () => {
      revealed = null;
      const value = await exportCloudPassphrase(row.id);
      if (mounted && value) revealed = { row, value };
    });
    await tick();
    if (button.isConnected && document.activeElement === document.body) button.focus({ preventScroll: true });
  }

  function copy(value: string) {
    void run(async () => {
      try { await navigator.clipboard.writeText(value); }
      catch { throw new Error(t("无法写入剪贴板，请手动复制")); }
    }, t("已复制加密口令"));
  }

  let outgoing = $state.raw<OutgoingCloudOffer[]>([]);
  let recipient = $state("");
  let selected = $state<(string | null)[]>([]);
  let offerError = $state("");
  let sendButton: HTMLButtonElement | undefined;
  let offerRequest = 0;

  async function refreshOffers() {
    const request = ++offerRequest;
    try {
      const offers = await cloudOfferStatus();
      if (request === offerRequest) outgoing = offers;
    } catch {
      // Keep withdrawal available until the host confirms expiry or receipt.
    }
  }

  $effect(() => {
    if (!outgoing.length) return;
    const timer = setInterval(() => {
      if (!document.hidden && !busy) void refreshOffers();
    }, 5000);
    return () => clearInterval(timer);
  });

  async function closeSend() {
    recipient = offerError = "";
    selected = [];
    await tick();
    revealControl(sendButton);
  }

  async function send(id: string) {
    const ids = transferable.filter(row => selected.includes(row.id)).map(row => row.id);
    if (busy || !ids.length) return;
    busy = true;
    offerRequest++;
    try {
      const offer = await offerCloudKeys(id, ids, includeHub);
      if (includeHub) void lanSync.refresh().catch(() => null);
      outgoing = [...outgoing.filter(item => item.peerId !== id), offer];
      recipient = offerError = "";
      selected = [];
      busy = false;
      await tick();
      revealControl(document.getElementById("withdraw-" + id));
    } catch {
      offerError = t("发送失败，请检查登录凭据和设备连接。");
    } finally {
      busy = false;
    }
  }

  const paused = $derived(cloudSync.health === "paused");
  let testing = $state<string | null | undefined>();
  let panel = $state.raw<Panel | null>(null);
  let opener: HTMLElement;
  let repositoryHeading = $state<HTMLElement>();

  function openPanel(next: Panel, button: HTMLElement) {
    revealed = null;
    opener = button;
    panel = next;
  }

  async function closePanel() {
    panel = null;
    await tick();
    (opener.isConnected && !opener.matches(":disabled") ? opener : repositoryHeading)?.focus({ preventScroll: true });
  }

  const browseTargets = $derived(rows.filter(r => r.status.enabled && !r.status.paused).map(browseTarget));

  function browseTarget({ id, status }: Row) {
    return {
      id, title: cloudService(status.backend) + " — " + labelFor(status.backend),
      needsPassphrase: status.encrypt && !status.hasPassphrase,
    };
  }

  function browse(row: Row, opener: HTMLElement) {
    openPanel({ kind: "browse", target: browseTarget(row) }, opener);
  }

  function setSchedule(launch: boolean, exit: boolean) {
    const view = cloudView;
    if (!view?.enabled) return;
    void run(async () => {
      await configureCloud({ enabled: true, backend: view.backend, encrypt: view.encrypt,
        autoSyncOnLaunch: launch, autoSyncOnExit: exit });
      await cloudSync.refresh();
    });
  }

  async function testSaved(row: Row) {
    if (busy || cloudSync.probing || row.status.paused) return;
    const { id } = row;
    busy = true;
    testing = id;
    try {
      if (id !== null) await testRepository(id, null);
      else await testCloudConnection();
      cloudSync.recordTest(id, null);
    } catch (e) {
      cloudSync.recordTest(id, String(e));
    } finally {
      testing = undefined;
      busy = false;
    }
  }

  async function togglePaused({ id, status }: Row) {
    await run(async () => {
      await setRepositoryPaused(id, !status.paused);
      await cloudSync.configurationSaved();
    });
  }

  function confirmRemove(row: Row) {
    const { id } = row;
    const label = labelFor(row.status.backend);
    const text = t("移除「{0}」？仅清除本机配置和凭据，保留存档。", label);
    pendingConfirm = {
      text, label: t("移除"),
      act: () => run(async () => {
        revealed = null;
        if (id === null) await clearCloudConfig();
        else await removeRepository(id);
        // Promotion changes which credentials the primary slot refers to.
        panel = null;
        await cloudSync.configurationSaved();
      }, t("已移除「{0}」", label)),
    };
  }

  async function refresh() {
    try {
      await Promise.all([lanSync.refresh(), cloudSync.refresh()]);
    } catch (e) {
      error = String(e);
    } finally {
      loading = false;
    }
  }

  async function syncAllCloudSaves() {
    if (busy || cloudSync.syncingAll || cloudSync.probing) return;
    error = "";
    notice = "";
    try {
      const report = await cloudSync.syncAll();
      if (!report) return;
      await refresh();
      const healthProblem =
        report.health.status === "auth_error" || report.health.status === "offline"
          ? (report.health.error ?? t("云端连接不可用"))
          : "";
      if (report.attempted === 0) {
        if (healthProblem) error = healthProblem;
        else notice = t("没有可同步的已追踪存档");
        return;
      }
      const parts: string[] = [];
      if (report.uploaded) parts.push(t("上传 {0} 款", report.uploaded));
      if (report.pulled) parts.push(t("拉取 {0} 款", report.pulled));
      if (report.upToDate) parts.push(t("已最新 {0} 款", report.upToDate));
      if (report.conflicts) parts.push(t("冲突 {0} 款", report.conflicts));
      if (report.failed) parts.push(t("失败 {0} 款", report.failed));
      if (healthProblem) parts.push(healthProblem);
      const summary = parts.join(" · ");
      if (report.conflicts || report.failed || healthProblem) {
        error = summary;
        if (report.conflicts) expanded = true;
      } else {
        notice = summary || t("云端存档已是最新");
      }
    } catch (e) {
      error = String(e);
    }
  }

  async function refreshCloudHealth() {
    if (!cloudView?.enabled || cloudSync.probing || busy) return;
    error = "";
    notice = "";
    await cloudSync.probe(true);
    await refresh();
  }

  async function retryAllPending() {
    if (busy || cloudSync.retrying) return;
    error = "";
    notice = "";
    const res = await cloudSync.retryPending(true);
    if (res && res.synced > 0 && res.remaining.length === 0) {
      notice = t("云同步完成");
    } else if (res?.health.error) {
      error = res.health.error;
    }
  }

  async function refreshLanPresence() {
    if (!statusView?.enabled || statusView.peers.length === 0 || lanSync.probing || busy) return;
    error = "";
    await lanSync.probe(true);
  }

  const receivers = $derived((statusView?.peers ?? []).filter(peer => peer.platform !== "windows"));
  let shareGameId = $state("");
  let shareRevision = $state(0);
  function focusPeers(node: HTMLElement) {
    const visit = nav.visit;
    if (!visit.shareGame) return;
    shareGameId = visit.shareGame;
    visit.shareGame = undefined;
    void tick().then(() => {
      revealControl(node.querySelector<HTMLElement>("h2"));
    });
  }

  onMount(() => {
    if (device.windowsNative) {
      void call("windows_companion", {}, { startup: false }).then(prefs => {
        startup = prefs.startup;
      }).catch(() => {});
    }
    const visit = nav.visit;
    void refreshOffers();
    void refresh().then(async () => {
      await tick();
      if (visit.browseCloud && repositoryHeading?.isConnected && !panel) {
        visit.browseCloud = false;
        if (rows.length > 1 && !cloudSync.probes.length) await cloudSync.probe(false);
        if (panel || !repositoryHeading?.isConnected) return;
        const row = browseDefault(rows, cloudSync.probes);
        if (row) browse(row, repositoryHeading);
        else openPanel({ kind: "browse", target: null }, repositoryHeading);
      }
      if (cloudSync.enabled) void cloudSync.probe(false);
      if (lanSync.enabled && lanSync.peerCount > 0) {
        void lanSync.probe(true);
      }
    });
    const onVisible = () => {
      if (document.visibilityState === "visible") void refresh();
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      mounted = false;
      revealed = null;
      document.removeEventListener("visibilitychange", onVisible);
    };
  });

  async function run(work: () => Promise<void>, okMsg?: string) {
    if (busy) return;
    busy = true;
    error = notice = "";
    try {
      await work();
      if (okMsg) notice = okMsg;
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }

  function startRename() {
    nameDraft = statusView?.deviceName ?? "";
    editingName = true;
  }

  async function saveName() {
    const trimmed = nameDraft.trim();
    if (!trimmed) return;
    await run(async () => {
      const renamed = await renameSyncDevice(trimmed);
      lanSync.invalidateStatus();
      lanSync.status = renamed;
      editingName = false;
    }, t("已更新设备名称"));
  }

  function confirmRemovePeer(deviceId: string, deviceName: string) {
    pendingConfirm = {
      text: t("移除已配对设备「{0}」？移除后将不再与它同步存档。", deviceName),
      label: t("移除"),
      act: () =>
        run(async () => {
          await removeLanPeer(deviceId);
          if (recipient === deviceId) recipient = "";
          void refreshOffers();
          await lanSync.refresh();
        }, t("已移除「{0}」", deviceName)),
    };
  }
</script>

{#snippet health(state: CloudHealthStatus, detail?: string | null)}
  {@const warn = state === "degraded" || (state === "offline" && cloudSync.pending.length > 0)}
  <span class="health-badge" class:warn class:ok={state === "connected"} class:danger={state === "auth_error"}
    title={detail ?? undefined}>
    <span class="status-dot" class:warn class:ok={state === "connected"} class:danger={state === "auth_error"}
      class:muted={!warn && state !== "connected" && state !== "auth_error"} aria-hidden="true"></span>
    {#if state === "paused"}{t("已暂停")}
    {:else if state === "checking"}{t("检测中…")}
    {:else if state === "connected"}{t("已连接")}
    {:else if state === "degraded"}{t("部分同步位置离线")}
    {:else if state === "auth_error"}{t("凭据异常")}
    {:else if state === "offline"}{t("离线")}
    {:else}{t("未检测")}{/if}
  </span>
{/snippet}

<Subpage title={t("存档与同步")} grouped>
  {#if error}
    <p class="alert" role="alert">{error}</p>
  {/if}
  {#if notice}
    <p class="status" role="status">{notice}</p>
  {/if}

  {#if pendingConfirm}
    <ActionConfirmation request={pendingConfirm} {busy} onclose={() => (pendingConfirm = null)} />
  {/if}

  {#if loading}
    <p class="empty">{t("正在读取同步设置…")}</p>
  {:else if statusView}
    <div class="section-stack">
      <CloudOfferInbox bind:busy />
      {#if onboarding}<LanPairingPanel {statusView} bind:busy />{/if}
      <PortableSettings bind:busy />
      <section class="sec" aria-labelledby="sync-self">
        <h2 id="sync-self">{t("本机")}</h2>
        <div class="row">
          {#if editingName}
            <div class="inline-form">
              <input
                aria-label={t("设备名称")}
                class="field"
                type="text"
                maxlength="64"
                placeholder={t("设备名称")}
                bind:value={nameDraft}
                onkeydown={(e) => {
                  if (e.isComposing) return;
                  if (e.key === "Enter") void saveName();
                  if (e.key === "Escape") editingName = false;
                }}
              />
              <button class="primary" disabled={busy || !nameDraft.trim()} onclick={() => void saveName()}>
                {t("保存")}
              </button>
              <button class="quiet" disabled={busy} onclick={() => (editingName = false)}>
                {t("取消")}
              </button>
            </div>
          {:else}
            <span class="t two">
              <span>{statusView.deviceName}</span>
              <span class="meta">
                {formatPlatform(statusView.platform)} · {t("指纹")} <span class="mono">{statusView.fingerprint}</span>
              </span>
            </span>
            <button class="quiet" disabled={busy} onclick={startRename}>{t("改名")}</button>
          {/if}
        </div>
        <PlaytimeSync />
        <SubtitleSyncSetting />
      </section>

      <section class="sec" aria-labelledby="sync-peers" use:focusPeers>
        <div class="sec-head">
          <h2 id="sync-peers" tabindex="-1">{t("已配对设备")}</h2>
          {#if statusView.enabled && statusView.peers.length > 0}
            <button
              class="quiet"
              type="button"
              disabled={lanSync.probing || busy}
              onclick={() => void refreshLanPresence()}
            >
              {lanSync.probing ? t("检测中…") : t("刷新")}
            </button>
          {/if}
        </div>
        {#if hosting && startup === false}
          <p class="hint">{t("本机托管仅在 Hitode 运行时可用")}
            <button class="quiet" onclick={() => nav.go({ name: "settings" }, { focusCompanion: true })}>{t("去设置…")}</button>
          </p>
        {/if}
        {#if device.windowsNative && shareGameId}
          <SendGamePanel gameId={shareGameId} peers={receivers} onchanged={() => shareRevision++} onclose={() => shareGameId = ""} />
        {/if}
        {#if statusView.peers.length === 0}
          <p class="empty">{t("暂无已配对设备")}</p>
        {:else}
          {#each statusView.peers as peer (peer.deviceId)}
            {@const online = lanSync.isOnline(peer.deviceId)}
            <div class="row" transition:unfold>
              <span class="t two">
                <span class="peer-title">
                  <span class="status-dot" class:ok={online} class:muted={!online} aria-hidden="true"></span>
                  <span>{peer.deviceName}</span>
                </span>
                <span class="meta">
                  {formatPlatform(peer.platform)} · <span class="mono">{peer.fingerprint}</span>
                  {#if online}
                    · {t("在线")}
                  {:else if peer.lastSeenAt}
                    · {t("最近连接 {0}", formatSaveTime(peer.lastSeenAt))}
                  {:else if lanSync.probed}
                    · {t("离线")}
                  {/if}
                </span>
              </span>
              <button
                class="quiet"
                disabled={busy}
                onclick={() => confirmRemovePeer(peer.deviceId, peer.deviceName)}
              >
                {t("移除")}
              </button>
            </div>
            {@const offer = outgoing.find(item => item.peerId === peer.deviceId)}
            {#if offer}
              <div class="row compact">
                <span class="t" role="status">{t("已发送 {0} 项配置，等待接收", offer.repositories.length)}</span>
                <button class="quiet" id={"withdraw-" + peer.deviceId} disabled={busy} onclick={() => run(async () => {
                  offerRequest++;
                  await cancelCloudOffer(peer.deviceId);
                  outgoing = outgoing.filter(item => item.peerId !== peer.deviceId);
                })}>{t("撤回")}</button>
              </div>
            {:else if online && transferable.length}
              <div class="row-acts peer-acts">
                <button class="quiet" disabled={busy || !!recipient} onclick={e => {
                  sendButton = e.currentTarget;
                  selected = transferable.map(row => row.id);
                  recipient = peer.deviceId;
                }}>{t("发送云同步配置…")}</button>
              </div>
            {/if}
            {#if recipient === peer.deviceId}
              <CloudPanel title={t("发送给「{0}」", peer.deviceName)} focus="input" {busy} error={offerError} notice="" done={false} onclose={closeSend}>
                <span class="meta">{t("指纹")} <bdi>{peer.fingerprint}</bdi> · {t("3 分钟内有效")}</span>
                {#if includeHub}
                  <span class="meta">{t("将同时允许此设备访问本机托管存档")}</span>
                {/if}
                {#each transferable as repo (repo.id)}
                  <label class="repo-option">
                    <input type="checkbox" disabled={busy} checked={selected.includes(repo.id)}
                      onchange={e => selected = e.currentTarget.checked ? [...selected, repo.id] : selected.filter(id => id !== repo.id)} />
                    <bdi>{cloudService(repo.status.backend)} — {labelFor(repo.status.backend)}</bdi>
                  </label>
                {/each}
                {#snippet actions()}
                  <button class="primary" disabled={busy || !online || !selected.length} onclick={() => send(peer.deviceId)}>
                    {t("发送所选配置（{0}）", selected.length)}
                  </button>
                {/snippet}
              </CloudPanel>
            {/if}
            {#if hosting}
              <div class="row compact">
                <span class="t two">
                  <span>{t("允许读写本机存档仓库")}</span>
                </span>
                <SettingsSwitch
                  touch={device.touch}
                  label={t("允许「{0}」读写本机存档仓库", peer.deviceName)}
                  checked={statusView.hubPeers.includes(peer.deviceId)}
                  disabled={busy}
                  onchange={(enabled) => void run(async () => {
                    await setHubAccess(peer.deviceId, enabled);
                    await lanSync.refresh();
                  })}
                />
              </div>
            {/if}
            {#if device.windowsNative && peer.platform !== "windows"}
              <LibraryGrants peer={peer.deviceId} name={peer.deviceName} {online} revision={shareRevision} />
            {:else if !device.windowsNative && peer.platform === "windows"}
              <SharedLibrary peer={peer.deviceId} name={peer.deviceName} />
            {/if}
          {/each}
        {/if}
      </section>
    </div>
    <div class="section-stack">
      {#if !onboarding}<LanPairingPanel {statusView} bind:busy />{/if}

      <section class="sec" aria-labelledby="sync-cloud">
        <div class="sec-head">
          <div class="sec-title-group">
            <h2 id="sync-cloud" bind:this={repositoryHeading} tabindex="-1">{t("云同步与备份")}</h2>
            {#if rows.length > 1 && cloudView?.enabled}{@render health(cloudSync.health, cloudSync.lastError)}{/if}
          </div>
          {#if cloudView?.enabled}
            <div class="row-acts">
              <button
                class="quiet accent-text"
                type="button"
                disabled={paused || cloudSync.syncingAll || cloudSync.probing || cloudSync.retrying || busy}
                onclick={() => void syncAllCloudSaves()}
              >
                {cloudSync.syncingAll ? t("正在同步…") : t("同步全部存档")}
              </button>
              <button
                class="quiet"
                type="button"
                disabled={paused || cloudSync.probing || cloudSync.syncingAll || busy}
                onclick={() => void refreshCloudHealth()}
              >
                {cloudSync.probing ? t("检测中…") : t("刷新")}
              </button>
            </div>
          {/if}
        </div>
        {#each rows as row (row.id)}
          {@const { id, status } = row}
          {@const service = cloudService(status.backend)}
          {@const label = labelFor(status.backend)}
          {@const probe = cloudSync.probes.find(p => p.id === id)}
          {@const connection = rows.length === 1 ? cloudSync.health : probe?.status ?? "unknown"}
          {@const problem = row.error ?? (rows.length === 1 ? cloudSync.lastError : probe?.error)}
          {@const checking = testing === id || cloudSync.probing}
          {@const passphrase = revealed?.row.id === id && revealed.row.status === status ? revealed.value : null}
          {@const editing = panel?.kind === "edit" && panel.id === id}
          <div class="row repository-row destination" role="group" aria-label={service + " — " + label}>
            <div class="t two">
              <div class="sec-title-group">
                {service}
                {@render health(status.paused ? "paused" : row.error ? "auth_error" : checking ? "checking" : connection)}
              </div>
              <span class="location">{label}</span>
              <span class="meta">{status.lastSyncedAt ? t("最近同步 {0}", formatSaveTime(status.lastSyncedAt)) : t("尚未同步")}</span>
              {#if problem}
                <span class="alert location" role="alert">{problem}</span>
              {/if}
            </div>
            <div class="row-acts">
              <button class="quiet" disabled={busy || !status.enabled || status.paused}
                onclick={(event) => browse(row, event.currentTarget)}>{t("浏览存档…")}</button>
              <button class="quiet" disabled={busy}
                onclick={() => togglePaused(row)}>
                {status.paused ? t("同步|恢复") : t("暂停")}
              </button>
              <button class="quiet" disabled={busy || status.paused || cloudSync.probing || cloudSync.retrying || cloudSync.syncingAll}
                onclick={() => testSaved(row)}>{testing === id ? t("正在测试…") : t("测试连接")}</button>
              {#if status.encrypt && status.hasPassphrase}
                <button class="quiet" disabled={busy} aria-expanded={!!passphrase}
                  onclick={(e) => reveal(row, e.currentTarget)}>{passphrase ? t("隐藏口令") : t("查看口令")}</button>
                {#if passphrase}
                  <button class="quiet" disabled={busy} onclick={() => copy(passphrase)}>{t("复制")}</button>
                {/if}
              {/if}
              <button class="quiet" disabled={busy || editing}
                onclick={(e) => openPanel({ kind: "edit", id }, e.currentTarget)}>
                {editing ? t("编辑中") : t("编辑")}
              </button>
              {#if status.backend.kind === "webDav" || status.backend.kind === "s3" || status.backend.kind === "smb"}
                <button class="quiet" disabled={busy}
                  onclick={(e) => openPanel({ kind: "export", id, title: t("导出配置：{0} — {1}", service, label) }, e.currentTarget)}>
                  {t("导出配置…")}
                </button>
              {/if}
              <button class="quiet destructive" disabled={busy} onclick={() => confirmRemove(row)}>{t("移除")}</button>
            </div>
            {#if passphrase}
              <bdi class="mono revealed">{passphrase}</bdi>
            {/if}
          </div>
        {:else}
          <p class="hint">{t("用于跨网络同步或云端备份")}</p>
        {/each}

        {#if room}
          <div class="toolbar">
            <button class="primary" disabled={busy}
              onclick={(e) => openPanel({ kind: "add" }, e.currentTarget)}>{t("添加云同步")}</button>
          </div>
        {/if}
        {#if cloudView?.enabled}
          <div class="row compact">
            <span class="t">{t("启动前自动同步")}</span>
            <SettingsSwitch
              touch={device.touch}
              label={t("启动前自动同步")}
              disabled={busy}
              checked={cloudView.autoSyncOnLaunch}
              onchange={(v) => setSchedule(v, cloudView!.autoSyncOnExit)}
            />
          </div>
          <div class="row compact last">
            <span class="t">{t("退出后自动同步")}</span>
            <SettingsSwitch
              touch={device.touch}
              label={t("退出后自动同步")}
              disabled={busy}
              checked={cloudView.autoSyncOnExit}
              onchange={(v) => setSchedule(cloudView!.autoSyncOnLaunch, v)}
            />
          </div>
        {/if}

        {#if cloudView?.enabled && cloudSync.pending.length > 0}
          {@const hasDangerPending = cloudSync.pending.some((p) => p.reason === "auth" || p.reason === "conflict")}
          {@const canRetryNow = hasRetryablePending(cloudSync.pending, true)}
          {@const firstConflict = cloudSync.pending.find((p) => p.reason === "conflict")}
          <div class="row compact" transition:unfold>
            <button class="sync-disclosure" aria-expanded={expanded} onclick={() => expanded = !expanded}>
              <span class="status-dot" class:muted={paused} class:danger={!paused && hasDangerPending} class:warn={!paused && !hasDangerPending} aria-hidden="true"></span>
              <span>{t("{0} 项待上传", cloudSync.pending.length)}</span>
              <Icon name="chevron-down" size={14} />
            </button>
            {#if canRetryNow}
              <button
                class="quiet"
                disabled={paused || busy || cloudSync.retrying}
                onclick={() => void retryAllPending()}
              >
                {cloudSync.retrying ? t("正在上传存档…") : t("立即上传")}
              </button>
            {:else if firstConflict}
              <button
                class="quiet"
                disabled={busy}
                onclick={() => nav.go({ name: "game-saves", gameId: firstConflict.gameId })}
              >
                {t("处理")}
              </button>
            {/if}
          </div>
          {#if expanded}
            <div class="pending-list">
              {#each cloudSync.pending as item (item.gameId)}
                <div class="row repository-row">
                  <span class="t two">
                    <span>{library.get(item.gameId)?.title ?? item.gameId}</span>
                    <span class="meta">{item.reason === "conflict" ? t("有同步冲突") : item.reason === "auth" ? t("凭据异常") : item.reason === "offline" ? t("离线") : t("上传失败")}</span>
                    {#if item.lastError}<span class="alert location">{item.lastError}</span>{/if}
                  </span>
                  <div class="row-acts">
                    {#if item.reason !== "conflict"}
                      <button class="quiet" disabled={paused || busy || cloudSync.retrying} onclick={() => void cloudSync.retryPending(true, item.gameId)}>{t("重试")}</button>
                    {/if}
                    <button class="quiet" onclick={() => nav.go({ name: "game-saves", gameId: item.gameId })}>{t("管理存档")}</button>
                  </div>
                </div>
              {/each}
            </div>
          {/if}
        {/if}

        <details>
          <summary class="sync-disclosure" tabindex="0">
            {t("导入与恢复")} <Icon name="chevron-down" size={14} />
          </summary>
          <div class="toolbar recovery">
            <button class="quiet" disabled={busy}
              onclick={(e) => openPanel({ kind: "import" }, e.currentTarget)}>{t("导入同步配置…")}</button>
            <button class="quiet" disabled={busy}
              onclick={(event) => openPanel({ kind: "browse", target: null }, event.currentTarget)}>{t("从本地备份目录恢复…")}</button>
          </div>
        </details>

        {#key panel}
          {#if panel?.kind === "edit" || panel?.kind === "add"}
            {@const target = panel}
            {@const row = target.kind === "edit" ? rows.find(r => r.id === target.id) : null}
            {#if row !== undefined}
              <CloudRepositoryEditor {sources}
                title={row ? t("正在编辑：{0} — {1}", cloudService(row.status.backend), labelFor(row.status.backend)) : t("添加云同步")}
                id={row?.id ?? null} saved={row?.status ?? null}
                peers={statusView.peers} bind:busy onclose={closePanel} />
            {/if}
          {:else if panel?.kind === "browse"}
            <CloudBrowsePanel {sources} targets={browseTargets} initial={panel.target} bind:busy onclose={closePanel} />
          {:else if panel}
            <CloudTransferPanel target={panel.kind === "export" ? panel : null} bind:busy onclose={closePanel} />
          {/if}
        {/key}
      </section>
    </div>
  {/if}
</Subpage>

<style>
  h2 {
    margin: 0 0 4px;
    font-size: var(--text-caption);
    font-weight: 500;
    color: var(--fg3);
    letter-spacing: 0.04em;
  }
  /* In a single column the stacks dissolve. Keep pairing above devices. */
  [aria-labelledby="sync-peers"] { order: 1; }
  [aria-labelledby="sync-cloud"] { order: 2; }
  .sec {
    display: flex;
    flex-direction: column;
  }
  .repo-option { overflow-wrap: anywhere; display: flex; align-items: flex-start; gap: 8px; font-size: var(--text-body); line-height: 1.4; cursor: pointer; }
  .repo-option input { flex: 0 0 auto; margin: 2px 0 0; }
  .peer-acts { padding: 4px 0 6px; }
  .pending-list { max-height: 40vh; overflow: auto; overscroll-behavior: contain; padding-inline-end: 4px; }
  .sec-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    margin-bottom: 4px;
  }
  .sec-head h2 {
    margin: 0;
  }
  .sec-title-group {
    display: inline-flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .health-badge {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    font-size: var(--text-caption);
    color: var(--fg3);
    white-space: nowrap;
  }
  .health-badge.ok { color: var(--ok); }
  .health-badge.warn { color: var(--warn); }
  .health-badge.danger { color: var(--danger); }
  .status-dot {
    display: inline-block;
    width: 7px;
    height: 7px;
    border-radius: 50%;
    flex: 0 0 auto;
    background: var(--fg3);
  }
  .status-dot.ok { background: var(--ok); }
  .status-dot.warn { background: var(--warn); }
  .status-dot.danger { background: var(--danger); }
  .status-dot.muted { background: var(--fg3); opacity: 0.38; }
  .row > .sync-disclosure { flex: 1; width: auto; }
  .peer-title {
    display: inline-flex;
    align-items: center;
    gap: 7px;
  }
  .row {
    min-height: var(--row-height);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    border-bottom: 1px solid var(--line);
    padding: 8px 0;
    box-sizing: border-box;
  }
  .t {
    flex: 1;
    min-width: 0;
    font-size: var(--row-size);
    color: var(--fg);
  }
  .row-acts { display: flex; flex-wrap: wrap; gap: 6px; min-width: 0; }
  .revealed { padding: var(--inline-gap); background: var(--field); border-radius: var(--radius-control); overflow-wrap: anywhere; user-select: all; white-space: pre-wrap; }
  .destination { align-items: stretch; flex-direction: column; padding-block: var(--form-gap); border-bottom: none; }
  .destination .two { flex: auto; }
  .destination + .destination { border-top: 1px solid var(--line); }
  .destination .location:not(.alert) { color: var(--fg2); font-size: var(--text-body); }
  .repository-row { flex-wrap: wrap; gap: 8px; }
  .repository-row .two { overflow-wrap: anywhere; }
  .pending-list .two { flex: 1 1 12rem; }
  .location { overflow-wrap: anywhere; }
  .t.two {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .meta {
    font-size: var(--text-caption);
    color: var(--fg3);
  }
  .toolbar {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    padding: 12px 0 4px;
  }
  .toolbar.recovery { padding-block: 0 var(--inline-gap); }
  .inline-form {
    flex: 1;
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .row.compact {
    min-height: var(--row-height-sm);
    padding: 4px 0;
  }
  .row.compact.last {
    border-bottom: none;
  }
  .field { width: 100%; }
  .inline-form .field {
    flex: 1 1 200px;
    width: auto;
  }
  .alert,
  .status {
    margin: 0;
    padding: 10px 12px;
    border-radius: var(--radius-control);
    background: var(--field);
    font-size: var(--text-caption);
  }
  .alert {
    color: var(--danger);
  }
  .status {
    color: var(--fg2);
  }
  .empty,
  .hint {
    margin: 10px 0 0;
    font-size: var(--text-caption);
    line-height: 1.5;
    color: var(--fg3);
  }
  .quiet,
  .primary {
    box-sizing: border-box;
    min-height: var(--action-height);
    height: auto;
    padding: 5px var(--action-padding);
    border-radius: var(--radius-pill);
    font-size: var(--action-size);
    line-height: 1.25;
    text-align: center;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    white-space: normal;
    max-width: 100%;
  }
</style>
