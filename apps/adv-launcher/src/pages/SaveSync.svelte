<script lang="ts">
  import { browseDefault } from "../lib/save-sync-health";
  import CloudOfferInbox from "../components/CloudOfferInbox.svelte";
  import CloudPanel from "../components/CloudPanel.svelte";
  import PortableSettings from "../components/PortableSettings.svelte";
  import SharedLibrary from "../components/SharedLibrary.svelte";
  import LibraryGrants from "../components/LibraryGrants.svelte";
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
  import { firstShareReceiver } from "../lib/sharing";
  import { nav } from "../lib/nav.svelte";
  import { formatSaveTime } from "../lib/saves.svelte";
  import { call } from "../lib/bridge";
  import { revealControl } from "../lib/reduced-motion";
  import {
    cancelCloudOffer, cloudOfferStatus, offerCloudKeys, type OutgoingCloudOffer,
    clearCloudConfig, cloudSync, configureCloud, configureRepository, exportCloudPassphrase,
    generateCloudPassphrase, formatPlatform, hasRetryablePending, lanSync,
    removeLanPeer, removeRepository, renameSyncDevice, setHubAccess, setRepositoryPaused,
    testCloudConnection, testRepository,
    type CloudBackendConfig, type CloudHealthStatus, type CloudStatusView,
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
  const hubs = $derived(new Set([cloudView, ...repositories.map(r => r.status)]
    .flatMap(view => view?.enabled && view.backend.kind === "hub" ? [view.backend.peer] : [])));
  const room = $derived(repositories.length < 7);
  let pendingConfirm = $state<Confirmation | null>(null);

  type Row = { id: string | null; status: CloudStatusView; error?: string | null };
  type Panel =
    | { kind: "browse"; target: { id: string | null; title: string; needsPassphrase: boolean } | null }
    | { kind: "edit"; id: string | null }
    | { kind: "add"; hubPeer?: string }
    | { kind: "export"; id: string | null; title: string }
    | { kind: "import" };

  const rows = $derived<Row[]>([
    ...(cloudView?.enabled || cloudView?.error ? [{ id: null, status: cloudView, error: cloudView.error ?? null }] : []),
    ...repositories,
  ]);
  const transferable = $derived(rows.filter(row => row.status.enabled && !row.error &&
    (["smb", "webDav", "s3"].includes(row.status.backend.kind) || localHub(row))));
  function localHub({ status }: Row) {
    return status.backend.kind === "hub" && !status.backend.peer;
  }
  const includeHub = $derived(transferable.some(row => localHub(row) && selected.includes(row.id)));
  const sources = $derived(rows.filter(({ status, error }) =>
    status.enabled && status.encrypt && status.hasPassphrase && !error
  ).map(({ id, status }) => ({ slot: id ?? "primary", label: id ? labelFor(status.backend) : t("主仓库") })));

  async function enableHub(opener: HTMLElement) {
    await run(async () => {
      const source = sources[0];
      const input = {
        enabled: true, backend: { kind: "hub" as const, peer: "" }, encrypt: true,
        autoSyncOnLaunch: cloudView?.autoSyncOnLaunch ?? true,
        autoSyncOnExit: cloudView?.autoSyncOnExit ?? true,
        reusePassphraseFrom: source?.slot ?? null,
        passphrase: source ? null : await generateCloudPassphrase(),
      };
      // A previously removed host may still have an encrypted repository on disk.
      try {
        await testRepository(null, input);
      } catch (e) {
        if (!/passphrase/i.test(String(e))) throw e;
        openPanel({ kind: "add", hubPeer: "" }, opener);
        error = t("请输入此仓库的正确加密口令。");
        return;
      }
      if (cloudView?.enabled) await configureRepository(null, input);
      else await configureCloud(input);
      await cloudSync.configurationSaved(true);
      notice = t("已启用本机存档仓库。在下方已配对设备中点击「发送仓库配置」即可免抄口令同步，或随时点击「查看口令」查看。");
    });
  }

  let mounted = true;
  let revealed = $state.raw<{ row: Row; value: string } | null>(null);
  $effect(() => {
    const current = revealed?.row;
    if (current && !rows.some(r => r.id === current.id && r.status === current.status)) revealed = null;
  });

  function reveal(row: Row) {
    void run(async () => {
      revealed = null;
      const value = await exportCloudPassphrase(row.id);
      if (mounted && value) revealed = { row, value };
    });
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
      offerError = t("无法发送，请检查仓库凭据和设备连接。");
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

  function labelFor(backend: CloudBackendConfig) {
    switch (backend.kind) {
      case "none": return t("选项|关闭");
      case "directory": return backend.path;
      case "hub": return !backend.peer
        ? t("本机") : statusView?.peers.find((p) => p.deviceId === backend.peer)?.deviceName ?? t("设备未配对");
      case "smb": return [backend.server, backend.share, backend.folder].filter(Boolean).join("/");
      case "webDav": return backend.url;
      case "s3": return [backend.endpoint, backend.bucket, backend.prefix].filter(Boolean).join("/");
    }
  }

  const browseTargets = $derived(rows.filter(r => r.status.enabled && !r.status.paused).map(browseTarget));

  function browseTarget({ id, status }: Row) {
    return {
      id, title: t("浏览存档…") + " — " + labelFor(status.backend),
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
    const next = repositories[0];
    const text = id !== null
      ? t("移除附加仓库「{0}」？仅清除本机配置和凭据，保留仓库中的存档。", labelFor(row.status.backend))
      : next
        ? t("移除主仓库并将「{0}」设为主仓库？仓库中的存档将保留。", labelFor(next.status.backend))
        : t("清除本机的仓库配置和凭据？仓库中的存档将保留。");
    pendingConfirm = {
      text, label: t("移除"),
      act: () => run(async () => {
        revealed = null;
        if (id === null) await clearCloudConfig();
        else await removeRepository(id);
        // Promotion changes which credentials the primary slot refers to.
        panel = null;
        await cloudSync.configurationSaved();
      }, id !== null ? t("已移除附加仓库") : next ? t("已更换主仓库") : t("已清除仓库配置")),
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
      notice = t("已同步到存档仓库");
    } else if (res?.health.error) {
      error = res.health.error;
    }
  }

  async function refreshLanPresence() {
    if (!statusView?.enabled || statusView.peers.length === 0 || lanSync.probing || busy) return;
    error = "";
    await lanSync.probe(true);
  }

  const firstReceiver = $derived(firstShareReceiver(statusView?.peers ?? []));
  function focusPeers(node: HTMLElement) {
    const visit = nav.visit;
    if (!visit.shareGame) return;
    void tick().then(() => {
      visit.shareGame = undefined;
      revealControl(node.querySelector<HTMLElement>("input[type=search]") ?? node.querySelector<HTMLElement>("h2"));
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
    {:else if state === "degraded"}{t("部分仓库离线")}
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
        <p class="meta">{t("只与已配对的设备和配置的存档仓库同步。不会自动上传到 NextMoe。")}</p>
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
        {#if device.windowsNative}
          {#if !hubs.has("")}
            <div class="pair-card">
              <span class="meta">{t("启用后，可直接向已配对设备发送仓库配置。")}</span>
              {#if room}
                <button class="secondary" disabled={busy || !!cloudView?.error} onclick={(e) => enableHub(e.currentTarget)}>{t("启用本机作为存档仓库")}</button>
              {:else}
                <span class="meta">{t("仓库已满，请先移除一个仓库。")}</span>
              {/if}
            </div>
          {:else if startup === false}
            <p class="hint">{t("其他设备同步时需保持 Hitode 运行。可在「设置 → 后台运行与存档追踪」中开启登录时启动。")}
              <button class="quiet" onclick={() => nav.go({ name: "settings" }, { focusCompanion: true })}>{t("去设置…")}</button>
            </p>
          {/if}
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
                <span class="t" role="status">{t("已发送 {0} 个仓库，等待接收", offer.repositories.length)}</span>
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
                }}>{t("发送仓库配置…")}</button>
              </div>
            {/if}
            {#if recipient === peer.deviceId}
              <CloudPanel title={t("发送给「{0}」", peer.deviceName)} focus="input" {busy} error={offerError} notice="" done={false} onclose={closeSend}>
                <span class="meta">{t("指纹")} <bdi>{peer.fingerprint}</bdi> · {t("3 分钟内有效")}</span>
                <span class="meta">{t("将通过加密连接发送所选仓库的配置、登录凭据和加密口令。")}</span>
                {#if includeHub}
                  <span class="meta">{t("发送本机托管仓库也会授权这台设备读写仓库。撤回发送不会撤销授权。")}</span>
                {/if}
                {#each transferable as repo (repo.id)}
                  <label class="repo-option">
                    <input type="checkbox" disabled={busy} checked={selected.includes(repo.id)}
                      onchange={e => selected = e.currentTarget.checked ? [...selected, repo.id] : selected.filter(id => id !== repo.id)} />
                    <bdi>{labelFor(repo.status.backend)}</bdi>
                  </label>
                {/each}
                {#snippet actions()}
                  <button class="primary" disabled={busy || !online || !selected.length} onclick={() => send(peer.deviceId)}>
                    {t("发送所选仓库（{0}）", selected.length)}
                  </button>
                {/snippet}
              </CloudPanel>
            {/if}
            {#if device.windowsNative}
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
              <LibraryGrants peer={peer.deviceId} name={peer.deviceName} initial={peer.deviceId === firstReceiver ? nav.visit.shareGame : undefined} />
            {:else if !device.windowsNative && peer.platform === "windows"}
              {#if online && lanSync.presence[peer.deviceId]?.hubAvailable && !hubs.has(peer.deviceId)}
                {#if room}
                  <div class="row-acts peer-acts">
                    <button class="quiet" disabled={busy} onclick={(e) => openPanel({ kind: "add", hubPeer: peer.deviceId }, e.currentTarget)}>
                      {t("添加为存档仓库…")}
                    </button>
                  </div>
                {:else}
                  <p class="hint">{t("仓库已满，请先移除一个仓库。")}</p>
                {/if}
              {/if}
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
            <h2 id="sync-cloud" bind:this={repositoryHeading} tabindex="-1">{t("存档仓库")}</h2>
            {#if cloudView?.enabled}{@render health(cloudSync.health, cloudSync.lastError)}{/if}
          </div>
          {#if cloudView?.enabled}
            <button
              class="quiet"
              type="button"
              disabled={paused || cloudSync.probing || busy}
              onclick={() => void refreshCloudHealth()}
            >
              {cloudSync.probing ? t("检测中…") : t("刷新")}
            </button>
          {/if}
        </div>
        {#each rows as row (row.id)}
          {@const { id, status } = row}
          {@const role = id === null ? t("主仓库") : t("附加仓库")}
          {@const label = labelFor(status.backend)}
          {@const probe = cloudSync.probes.find(p => p.id === id)}
          {@const checking = testing === id || cloudSync.probing}
          {@const editing = panel?.kind === "edit" && panel.id === id}
          <div class="row repository-row" role="group" aria-label={role + " — " + label}>
            <div class="t two">
              <div class="sec-title-group">
                {role}
                {@render health(status.paused ? "paused" : row.error ? "auth_error" : checking ? "checking" : probe?.status ?? "unknown")}
              </div>
              <span class="location">{label}</span>
              <span class="meta">{status.lastSyncedAt ? t("最近同步 {0}", formatSaveTime(status.lastSyncedAt)) : t("尚未同步")}</span>
              {#if row.error || probe?.error}
                <span class="alert location" role="alert">{row.error ?? probe?.error}</span>
              {/if}
            </div>
            <div class="row-acts">
              <button class="quiet" disabled={busy || !status.enabled || status.paused}
                onclick={(event) => browse(row, event.currentTarget)}>{t("浏览存档…")}</button>
              <button class="quiet" disabled={busy}
                onclick={() => togglePaused(row)}>
                {status.paused ? t("仓库|恢复") : t("暂停")}
              </button>
              <button class="quiet" disabled={busy || status.paused || cloudSync.probing || cloudSync.retrying}
                onclick={() => testSaved(row)}>{testing === id ? t("正在测试…") : t("测试连接")}</button>
              {#if status.encrypt && status.hasPassphrase && revealed?.row.id !== id}
                <button class="quiet" disabled={busy} onclick={() => reveal(row)}>{t("查看口令")}</button>
              {/if}
              <button class="quiet" disabled={busy || editing}
                onclick={(e) => openPanel({ kind: "edit", id }, e.currentTarget)}>
                {editing ? t("编辑中") : t("编辑")}
              </button>
              {#if status.backend.kind === "webDav" || status.backend.kind === "s3" || status.backend.kind === "smb"}
                <button class="quiet" disabled={busy}
                  onclick={(e) => openPanel({ kind: "export", id, title: t("导出配置：{0} — {1}", role, label) }, e.currentTarget)}>
                  {t("导出配置…")}
                </button>
              {/if}
              <button class="quiet destructive" disabled={busy} onclick={() => confirmRemove(row)}>{t("移除")}</button>
            </div>
            {#if revealed && revealed.row.id === id && revealed.row.status === status}
              {@const value = revealed.value}
              <div class="row-acts revealed">
                <bdi class="mono">{value}</bdi>
                <button class="quiet" onclick={() => copy(value)}>{t("复制")}</button>
                <button class="quiet" onclick={() => revealed = null}>{t("隐藏")}</button>
              </div>
            {/if}
          </div>
        {:else}
          <p class="empty">{t("尚未配置存档仓库")}</p>
        {/each}

        {#if room}
          <div class="toolbar">
            <button class="primary" disabled={busy}
              onclick={(e) => openPanel({ kind: "add" }, e.currentTarget)}>{t("添加存档仓库")}</button>
          </div>
        {/if}
        <details>
          <summary>{t("更多导入与恢复方式")}</summary>
          <div class="toolbar">
            <button class="quiet" disabled={busy}
              onclick={(e) => openPanel({ kind: "import" }, e.currentTarget)}>{t("导入配置…")}</button>
            <button class="quiet" disabled={busy}
              onclick={(event) => openPanel({ kind: "browse", target: null }, event.currentTarget)}>{t("用密钥读取本地仓库…")}</button>
          </div>
        </details>

        {#key panel}
          {#if panel?.kind === "edit" || panel?.kind === "add"}
            {@const target = panel}
            {@const row = target.kind === "edit" ? rows.find(r => r.id === target.id) : null}
            {#if row !== undefined}
              <CloudRepositoryEditor {sources}
                title={row ? t("正在编辑：{0} — {1}", row.id === null ? t("主仓库") : t("附加仓库"), labelFor(row.status.backend)) : t("正在添加新的存档仓库")}
                id={row?.id ?? null} saved={row?.status ?? null}
                hubPeer={target.kind === "add" ? target.hubPeer : undefined}
                peers={statusView.peers} bind:busy onclose={closePanel} />
            {/if}
          {:else if panel?.kind === "browse"}
            <CloudBrowsePanel {sources} targets={browseTargets} initial={panel.target} bind:busy onclose={closePanel} />
          {:else if panel}
            <CloudTransferPanel target={panel.kind === "export" ? panel : null} bind:busy onclose={closePanel} />
          {/if}
        {/key}

        {#if cloudView?.enabled}
          <div class="row compact">
            <span class="t">{t("启动游戏前检查所有仓库")}</span>
            <SettingsSwitch
              touch={device.touch}
              label={t("启动游戏前检查所有仓库")}
              disabled={busy}
              checked={cloudView.autoSyncOnLaunch}
              onchange={(v) => setSchedule(v, cloudView!.autoSyncOnExit)}
            />
          </div>
          <div class="row compact last">
            <span class="t">{t("退出游戏后同步到所有仓库")}</span>
            <SettingsSwitch
              touch={device.touch}
              label={t("退出游戏后同步到所有仓库")}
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
          <div class="row pending-row" transition:unfold>
            <button class="quiet pending-label" aria-expanded={expanded} onclick={() => expanded = !expanded}>
              <span aria-hidden="true">{expanded ? "▾" : "▸"}</span>
              <span class="status-dot" class:muted={paused} class:danger={!paused && hasDangerPending} class:warn={!paused && !hasDangerPending} aria-hidden="true"></span>
              <span>{t("{0} 项待上传", cloudSync.pending.length)}</span>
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
      </section>
    </div>
  {/if}
</Subpage>

<style>
  h2 {
    margin: 0 0 4px;
    font-size: 12px;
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
  .repo-option { display: flex; align-items: flex-start; gap: 8px; font-size: var(--text-body); line-height: 1.4; cursor: pointer; }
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
    font-size: 12px;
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
  .peer-title,
  .pending-label {
    display: inline-flex;
    align-items: center;
    gap: 7px;
  }
  .pending-row {
    min-height: 46px;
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
  .revealed { flex-basis: 100%; padding: var(--inline-gap); background: var(--field); border-radius: var(--radius-control); }
  .revealed bdi { flex: 1 1 12rem; overflow-wrap: anywhere; user-select: all; white-space: pre-wrap; }
  .repository-row { flex-wrap: wrap; gap: 8px; }
  .repository-row .two { flex: 1 1 12rem; overflow-wrap: anywhere; }
  .location { overflow-wrap: anywhere; }
  .t.two {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .meta {
    font-size: 12px;
    color: var(--fg3);
  }
  .toolbar {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    padding: 12px 0 4px;
  }
  .pair-card {
    margin-top: 10px;
    padding: 14px 16px;
    border-radius: 12px;
    background: var(--pop);
    border: 1px solid var(--line);
    display: flex;
    flex-direction: column;
    gap: 12px;
  }
  .pair-card .secondary { min-height: var(--action-height-lg); white-space: normal; }
  .inline-form {
    flex: 1;
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .row.compact {
    min-height: 46px;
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
  .empty,
  .hint {
    margin: 10px 0 0;
    font-size: 13px;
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
