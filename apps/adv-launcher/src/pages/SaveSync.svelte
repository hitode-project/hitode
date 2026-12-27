<script lang="ts">
  import SharedLibrary from "../components/SharedLibrary.svelte";
  import LibraryGrants from "../components/LibraryGrants.svelte";
  import PlaytimeSync from "../components/PlaytimeSync.svelte";
  import ActionConfirmation, { type Confirmation } from "../components/ActionConfirmation.svelte";
  import { unfold } from "../lib/transitions";
  import { onMount, tick } from "svelte";
  import Subpage from "../components/Subpage.svelte";
  import SettingsSeg from "../components/SettingsSeg.svelte";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import { formatSaveTime } from "../lib/saves.svelte";
  import { pairingQr } from "../lib/pairing-qr";
  import {
    clearCloudConfig,
    cloudSync,
    configureCloud,
    discoverLanPeers,
    exportCloudBundle,
    exportCloudPassphrase,
    formatPlatform,
    generateCloudPassphrase,
    hasRetryablePending,
    importCloudBundle,
    lanSync,
    pairLanPeer,
    removeLanPeer,
    renameSyncDevice,
    sameCloudBackendIdentity,
    setLanSyncEnabled,
    startLanPairing,
    stopLanPairing,
    testCloudConnection,
    type CloudBackendConfig,
    type CloudConfigureInput,
    type CloudStatusView,
    type DiscoveredPeer,
    type LanStatusView,
  } from "../lib/save-sync.svelte";

  let statusView = $state<LanStatusView | null>(null);
  let cloudView = $state<CloudStatusView | null>(null);
  const liveCloudView = $derived(cloudSync.status ?? cloudView);
  let loading = $state(true);
  let busy = $state(false);
  let discovering = $state(false);
  let testingCloud = $state(false);
  let error = $state("");
  let notice = $state("");

  let editingName = $state(false);
  let nameDraft = $state("");

  let addingPeer = $state(false);
  let peerAddress = $state("");
  let peerCode = $state("");
  let discovered = $state<DiscoveredPeer[]>([]);
  let scannedOnce = $state(false);

  // Cloud form state (end-to-end encryption defaults to ON).
  let cloudKind = $state<"none" | "webDav" | "s3">("none");
  let davUrl = $state("");
  let davUser = $state("");
  let davPass = $state("");
  let davAllowHttp = $state(false);

  let s3Endpoint = $state("");
  let s3Region = $state("auto");
  let s3Bucket = $state("");
  let s3Prefix = $state("");
  let s3AccessKey = $state("");
  let s3SecretKey = $state("");
  let s3PathStyle = $state(true);
  let s3AllowHttp = $state(false);

  let cloudEncrypt = $state(true);
  let cloudPassphrase = $state("");
  let passphraseField = $state<HTMLInputElement>();
  let passphraseError = $state(false);
  let showPassphrase = $state(false);
  let revealedPassphrase = $state<string | null>(null);
  let editingPassphrase = $state(false);
  let cloudAutoLaunch = $state(true);
  let cloudAutoExit = $state(true);
  let cloudHydrated = $state(false);

  let exportingCloud = $state(false);
  let exportProtectCode = $state("");
  let exportedBundle = $state("");
  let importingCloud = $state(false);
  let importBundleText = $state("");
  let importProtectCode = $state("");

  let pendingConfirm = $state<Confirmation | null>(null);

  const isUriInput = $derived(peerAddress.trim().startsWith("hitode-pair://"));
  const importNeedsCode = $derived(importBundleText.trim().startsWith("hitode-cloud://v2e#"));
  const sameSavedCloudBackend = $derived.by(() => {
    if (!cloudView) return false;
    const draft: CloudBackendConfig =
      cloudKind === "webDav"
        ? { kind: "webDav", url: davUrl, username: davUser }
        : cloudKind === "s3"
          ? {
              kind: "s3",
              endpoint: s3Endpoint,
              region: s3Region,
              bucket: s3Bucket,
              prefix: s3Prefix,
              accessKeyId: s3AccessKey,
            }
          : { kind: "none" };
    return sameCloudBackendIdentity(cloudView.backend, draft);
  });
  const passphraseLocked = $derived(
    Boolean(cloudView?.hasPassphrase && sameSavedCloudBackend && !editingPassphrase),
  );
  const canGeneratePassphrase = $derived(
    !passphraseLocked && !(sameSavedCloudBackend && cloudView?.knownRepoId),
  );
  const unpairedDiscovered = $derived(
    discovered.filter(
      (d) =>
        !d.paired &&
        !statusView?.peers.some(
          (p) => p.deviceId === d.deviceId || (p.lastAddr && p.lastAddr === d.addr),
        ),
    ),
  );

  function hydrateCloudForm(view: CloudStatusView) {
    cloudKind = view.backend.kind;
    if (view.backend.kind === "webDav") {
      davUrl = view.backend.url;
      davUser = view.backend.username;
      davAllowHttp = Boolean(view.backend.allowInsecureHttp);
    } else if (view.backend.kind === "s3") {
      s3Endpoint = view.backend.endpoint;
      s3Region = view.backend.region || "auto";
      s3Bucket = view.backend.bucket;
      s3Prefix = view.backend.prefix ?? "";
      s3AccessKey = view.backend.accessKeyId;
      s3PathStyle = view.backend.forcePathStyle ?? true;
      s3AllowHttp = Boolean(view.backend.allowInsecureHttp);
    }
    cloudEncrypt = view.encrypt;
    cloudAutoLaunch = view.autoSyncOnLaunch;
    cloudAutoExit = view.autoSyncOnExit;
    cloudHydrated = true;
  }

  function buildCloudInput(): CloudConfigureInput {
    let backend: CloudBackendConfig;
    if (cloudKind === "webDav") {
      backend = {
        kind: "webDav",
        url: davUrl.trim(),
        username: davUser.trim(),
        allowInsecureHttp: davAllowHttp,
      };
    } else if (cloudKind === "s3") {
      backend = {
        kind: "s3",
        endpoint: s3Endpoint.trim(),
        region: s3Region.trim() || "auto",
        bucket: s3Bucket.trim(),
        prefix: s3Prefix.trim(),
        accessKeyId: s3AccessKey.trim(),
        forcePathStyle: s3PathStyle,
        allowInsecureHttp: s3AllowHttp,
      };
    } else {
      backend = { kind: "none" };
    }
    return {
      enabled: cloudKind !== "none",
      backend,
      encrypt: cloudEncrypt,
      autoSyncOnLaunch: cloudAutoLaunch,
      autoSyncOnExit: cloudAutoExit,
      webdavPassword: davPass.trim() ? davPass : null,
      s3SecretAccessKey: s3SecretKey.trim() ? s3SecretKey : null,
      passphrase: cloudPassphrase.trim() ? cloudPassphrase : null,
      clearPassphrase: !cloudEncrypt,
    };
  }

  async function refresh() {
    error = "";
    try {
      const [lan, cloud] = await Promise.all([lanSync.refresh(), cloudSync.refresh()]);
      statusView = lan;
      cloudView = cloud;
      if (!cloudHydrated) hydrateCloudForm(cloud);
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
    const res = await cloudSync.probe(true);
    if (res?.status === "connected" && cloudSync.pending.length > 0) {
      await cloudSync.retryPending(false);
    }
  }

  async function retryAllPending() {
    if (busy || cloudSync.retrying) return;
    error = "";
    notice = "";
    const res = await cloudSync.retryPending(true);
    if (res && res.synced > 0 && res.remaining.length === 0) {
      notice = t("已同步到云端");
    } else if (res?.health.error) {
      error = res.health.error;
    }
  }

  async function refreshLanPresence() {
    if (!statusView?.enabled || statusView.peers.length === 0 || lanSync.probing || busy) return;
    error = "";
    await lanSync.probe(true);
    if (lanSync.status) statusView = lanSync.status;
  }

  const qrUri = $derived(device.windowsNative ? statusView?.pairing?.uri : null);
  const expiresAt = $derived(statusView?.pairing?.expiresAt);

  // A Windows pairing window can close early on a successful handshake or
  // lockout. Refresh only LAN status while it is open. Keep the original
  // deadline independent of the connection and of any in-flight refresh.
  $effect(() => {
    if (!expiresAt) return;
    const windows = device.windowsNative;
    let active = true;
    let polling = false;
    const poll = windows ? setInterval(async () => {
      if (busy || polling || document.hidden) return;
      polling = true;
      try {
        const lan = await lanSync.refresh();
        if (active && !busy && !lan.pairing) statusView = lan;
      } catch {
        // The local expiry timer still applies when the host is unavailable.
      } finally {
        polling = false;
      }
    }, 2000) : undefined;
    const waitMs = windows ? Math.max(0, expiresAt - Date.now()) : Math.max(250, expiresAt - Date.now() + 250);
    const timer = setTimeout(() => {
      if (windows && statusView) statusView.pairing = null;
      void refresh();
    }, waitMs);
    return () => {
      active = false;
      clearInterval(poll);
      clearTimeout(timer);
    };
  });

  function focusPeers(node: HTMLElement) {
    if (nav.visit.shareGame) void tick().then(() => node.scrollIntoView({ block: "start" }));
  }

  onMount(() => {
    void refresh().then(() => {
      if (cloudSync.enabled) void cloudSync.probe(false);
      if (lanSync.enabled && lanSync.peerCount > 0) {
        void lanSync.probe(true).then(() => {
          if (lanSync.status) statusView = lanSync.status;
        });
      }
    });
    const onVisible = () => {
      if (document.visibilityState === "visible") void refresh();
    };
    document.addEventListener("visibilitychange", onVisible);
    return () => document.removeEventListener("visibilitychange", onVisible);
  });

  async function run(work: () => Promise<void>, okMsg?: string) {
    if (busy) return;
    busy = true;
    error = "";
    notice = "";
    try {
      await work();
      await refresh();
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
      await renameSyncDevice(trimmed);
      editingName = false;
    }, t("已更新设备名称"));
  }

  async function toggleEnabled(enabled: boolean) {
    await run(async () => {
      await setLanSyncEnabled(enabled);
      if (!enabled && device.windowsNative && statusView) statusView.pairing = null;
    });
  }

  async function openPairingCode() {
    await run(async () => {
      await startLanPairing(180);
    });
  }

  async function closePairingCode() {
    await run(async () => {
      await stopLanPairing();
      if (device.windowsNative && statusView) statusView.pairing = null;
    });
  }

  async function copyPairingUri(uri: string) {
    try {
      await navigator.clipboard.writeText(uri);
      notice = t("已复制配对链接");
    } catch {
      error = t("无法写入剪贴板，请手动复制");
    }
  }

  async function scanNearby() {
    if (discovering) return;
    discovering = true;
    error = "";
    notice = "";
    try {
      discovered = await discoverLanPeers(1200);
      scannedOnce = true;
      await refresh();
    } catch (e) {
      error = String(e);
    } finally {
      discovering = false;
    }
  }

  function pickDiscovered(peer: DiscoveredPeer) {
    addingPeer = true;
    peerAddress = peer.addr;
    peerCode = "";
    notice = "";
    error = "";
  }

  async function submitPair() {
    const addr = peerAddress.trim();
    const code = peerCode.trim();
    if (!addr) return;
    if (!isUriInput && !code) {
      error = t("请输入另一台设备上显示的 8 位配对码");
      return;
    }
    await run(async () => {
      const paired = await pairLanPeer(addr, code);
      addingPeer = false;
      peerAddress = "";
      peerCode = "";
      discovered = discovered.map((d) =>
        d.deviceId === paired.deviceId ? { ...d, paired: true } : d,
      );
      notice = t("已配对「{0}」", paired.deviceName);
    });
  }

  function confirmRemovePeer(deviceId: string, deviceName: string) {
    pendingConfirm = {
      text: t("移除已配对设备「{0}」？移除后将不再与它同步存档。", deviceName),
      label: t("移除"),
      act: () =>
        run(async () => {
          await removeLanPeer(deviceId);
          discovered = discovered.map((d) =>
            d.deviceId === deviceId ? { ...d, paired: false } : d,
          );
        }, t("已移除「{0}」", deviceName)),
    };
  }

  async function saveCloudSettings() {
    if (
      cloudKind !== "none" &&
      cloudEncrypt &&
      !cloudPassphrase.trim() &&
      !(cloudView?.hasPassphrase && sameSavedCloudBackend)
    ) {
      error = "";
      notice = "";
      passphraseError = true;
      await tick();
      passphraseField?.focus({ preventScroll: true });
      passphraseField?.scrollIntoView({ block: "center" });
      return;
    }
    passphraseError = false;
    await run(async () => {
      cloudSync.notifyConfigChanged();
      const updated = await configureCloud(buildCloudInput());
      cloudView = updated;
      hydrateCloudForm(updated);
      davPass = "";
      s3SecretKey = "";
      cloudPassphrase = "";
      showPassphrase = false;
      revealedPassphrase = null;
      editingPassphrase = false;
      exportedBundle = "";
    }, cloudKind === "none" ? t("已关闭云端同步") : t("已保存云端同步配置"));
    if (liveCloudView?.enabled) {
      const res = await cloudSync.probe(true);
      if (res?.status === "connected" && hasRetryablePending(cloudSync.pending, true)) {
        await cloudSync.retryPending(true);
      }
    }
  }

  async function generateKey() {
    error = "";
    notice = "";
    try {
      cloudPassphrase = await generateCloudPassphrase();
      passphraseError = false;
      showPassphrase = true;
      revealedPassphrase = null;
      notice = t("已生成恢复密钥，请妥善保存");
    } catch (e) {
      error = String(e);
    }
  }

  async function togglePassphraseView() {
    error = "";
    if (cloudPassphrase.length > 0) {
      showPassphrase = !showPassphrase;
      return;
    }
    if (revealedPassphrase !== null) {
      revealedPassphrase = null;
      return;
    }
    if (!cloudView?.hasPassphrase) return;
    try {
      const saved = await exportCloudPassphrase();
      if (saved) {
        revealedPassphrase = saved;
      }
    } catch (e) {
      error = String(e);
    }
  }

  async function copyPassphrase() {
    error = "";
    notice = "";
    try {
      const text =
        cloudPassphrase.trim() ||
        revealedPassphrase ||
        (cloudView?.hasPassphrase ? await exportCloudPassphrase() : null);
      if (!text) return;
      await navigator.clipboard.writeText(text);
      notice = t("已复制加密口令");
    } catch {
      error = t("无法写入剪贴板，请手动复制");
    }
  }

  function fillRandomProtectCode() {
    const buf = new Uint32Array(1);
    crypto.getRandomValues(buf);
    exportProtectCode = String((buf[0] ?? 0) % 1_000_000).padStart(6, "0");
    exportedBundle = "";
  }

  async function copyCloudBundle() {
    if (busy) return;
    error = "";
    notice = "";
    try {
      const bundle = await exportCloudBundle(exportProtectCode);
      exportedBundle = bundle;
      try {
        await navigator.clipboard.writeText(bundle);
        notice = exportProtectCode.trim()
          ? t("已复制加密后的云端配置，请将保护码另行告知另一台设备")
          : t("已复制云端配置");
      } catch {
        notice = t("已生成云端配置，请从下方手动复制");
      }
    } catch (e) {
      error = String(e);
    }
  }

  function closeExportCloud() {
    exportingCloud = false;
    exportProtectCode = "";
    exportedBundle = "";
  }

  function closeImportCloud() {
    importingCloud = false;
    importBundleText = "";
    importProtectCode = "";
  }

  async function submitImportCloud() {
    const raw = importBundleText.trim();
    if (!raw) return;
    await run(async () => {
      cloudSync.notifyConfigChanged();
      const updated = await importCloudBundle(raw, importProtectCode);
      cloudView = updated;
      hydrateCloudForm(updated);
      davPass = "";
      s3SecretKey = "";
      cloudPassphrase = "";
      showPassphrase = false;
      revealedPassphrase = null;
      editingPassphrase = false;
      closeImportCloud();
    }, t("已导入云端同步配置"));
    if (liveCloudView?.enabled) {
      const res = await cloudSync.probe(true);
      if (res?.status === "connected" && hasRetryablePending(cloudSync.pending, true)) {
        await cloudSync.retryPending(true);
      }
    }
  }

  async function testCloud() {
    if (testingCloud || busy || cloudKind === "none") return;
    testingCloud = true;
    error = "";
    notice = "";
    try {
      const res = await testCloudConnection(buildCloudInput());
      if (sameSavedCloudBackend && liveCloudView?.enabled) {
        cloudSync.markHealthy();
      }
      if (!res.repoExisted) {
        notice = t("连接成功 · 尚未初始化同步仓库（保存后首次同步将创建）");
      } else if (res.repoEncrypted) {
        notice = t("连接成功 · 端到端加密仓库（{0} 台设备）", res.deviceCount);
      } else {
        notice = t("连接成功 · 未加密仓库（{0} 台设备）", res.deviceCount);
      }
    } catch (e) {
      const msg = String(e);
      if (sameSavedCloudBackend && cloudView?.enabled) {
        cloudSync.markError(msg);
      }
      error = msg;
    } finally {
      testingCloud = false;
    }
  }

  function confirmClearCloud() {
    pendingConfirm = {
      text: t("清除本机的云端同步配置与凭据？云端已上传的存档不会被删除。"),
      label: t("清除"),
      act: () =>
        run(async () => {
          cloudSync.notifyConfigChanged();
          const cleared = await clearCloudConfig();
          cloudView = cleared;
          davUrl = "";
          davUser = "";
          davPass = "";
          davAllowHttp = false;
          s3Endpoint = "";
          s3Region = "auto";
          s3Bucket = "";
          s3Prefix = "";
          s3AccessKey = "";
          s3SecretKey = "";
          s3PathStyle = true;
          s3AllowHttp = false;
          cloudPassphrase = "";
          showPassphrase = false;
          revealedPassphrase = null;
          editingPassphrase = false;
          closeExportCloud();
          hydrateCloudForm(cleared);
        }, t("已清除云端同步配置")),
    };
  }
</script>

<Subpage title={t("存档同步")} grouped>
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
    <section class="sec" aria-labelledby="sync-self">
      <h2 id="sync-self">{t("本机")}</h2>
      <div class="row">
        {#if editingName}
          <div class="inline-form">
            <input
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
      <p class="meta">{t("仅通过已配对的局域网设备或端到端加密的云存档同步。不会自动上传到 NextMoe。")}</p>
    </section>

    <section class="sec" aria-labelledby="sync-lan">
      <h2 id="sync-lan">{t("局域网同步")}</h2>
      <div class="row">
        <span class="t">{t("启用局域网同步")}</span>
        <SettingsSwitch
          touch={device.touch}
          label={t("启用局域网同步")}
          checked={statusView.enabled}
          onchange={(v) => void toggleEnabled(v)}
        />
      </div>
      <p class="meta">{t("启用后，附近设备可在配对前发现本机。共享游戏需要单独授权。")}</p>

      <div class="toolbar">
        {#if statusView.pairing}
          <button class="quiet" disabled={busy} onclick={() => void closePairingCode()}>
            {t("停止配对")}
          </button>
        {:else}
          <button class="primary" disabled={busy} onclick={() => void openPairingCode()}>
            {t("显示配对码")}
          </button>
        {/if}
        <button
          class="quiet"
          disabled={busy}
          onclick={() => {
            addingPeer = !addingPeer;
            error = "";
          }}
        >
          {addingPeer ? t("收起") : t("添加设备…")}
        </button>
        <button class="quiet" disabled={discovering || busy} onclick={() => void scanNearby()}>
          {discovering ? t("正在扫描…") : t("扫描附近设备")}
        </button>
      </div>

      {#if statusView.pairing}
        <div class="pair-card">
          <div class="pair-head">
            <span class="pair-title">{t("在另一台设备上输入此配对码")}</span>
            <span class="meta">{t("3 分钟内有效")}</span>
          </div>
          {#if qrUri}
            {#key qrUri}
              {#await pairingQr(qrUri) then image}
                {#if image}
                  <figure class="pair-qr">
                    <img src={image} alt={t("局域网配对二维码")} draggable="false" />
                    <figcaption class="meta">{t("扫码后，将配对链接粘贴到另一台设备的“添加设备”中。")}</figcaption>
                  </figure>
                {/if}
              {:catch}
                <!-- The pairing code and copy action remain available. -->
              {/await}
            {/key}
          {/if}
          <div class="pair-code mono">{statusView.pairing.code}</div>
          {#if statusView.pairing.addresses.length > 0}
            <div class="pair-addrs">
              <span class="meta">{t("本机地址")}</span>
              {#each statusView.pairing.addresses as addr (addr)}
                <span class="addr-pill mono">{addr}</span>
              {/each}
            </div>
          {/if}
          <div class="pair-acts">
            {#if statusView.pairing.uri}
              <button
                class="quiet"
                onclick={() => void copyPairingUri(statusView!.pairing!.uri!)}
              >
                {t("复制配对链接")}
              </button>
            {/if}
            <button class="quiet" disabled={busy} onclick={() => void closePairingCode()}>
              {t("停止配对")}
            </button>
          </div>
        </div>
      {/if}

      {#if addingPeer}
        <div class="pair-card">
          <div class="pair-title">{t("配对局域网设备")}</div>
          <div class="form-stack">
            <label class="form-row">
              <span class="meta">{t("设备地址或配对链接")}</span>
              <input
                class="field"
                type="text"
                placeholder="192.168.1.10:54321 或 hitode-pair://v2?..."
                bind:value={peerAddress}
              />
            </label>
            {#if !isUriInput}
              <label class="form-row">
                <span class="meta">{t("8 位配对码")}</span>
                <input
                  class="field mono"
                  type="text"
                  placeholder={t("不区分大小写")}
                  bind:value={peerCode}
                  onkeydown={(e) => {
                    if (e.key === "Enter") void submitPair();
                  }}
                />
              </label>
            {/if}
          </div>
          <div class="pair-acts">
            <button
              class="primary"
              disabled={busy || !peerAddress.trim() || (!isUriInput && !peerCode.trim())}
              onclick={() => void submitPair()}
            >
              {t("配对")}
            </button>
            <button class="quiet" disabled={busy} onclick={() => (addingPeer = false)}>
              {t("取消")}
            </button>
          </div>
        </div>
      {/if}

      {#if unpairedDiscovered.length > 0}
        <div class="sub-sec">
          <h3>{t("附近未配对设备")}</h3>
          {#each unpairedDiscovered as peer (peer.deviceId)}
            <div class="row" transition:unfold>
              <span class="t two">
                <span>{peer.deviceName}</span>
                <span class="meta">
                  {formatPlatform(peer.platform)} · <span class="mono">{peer.addr}</span>
                  {#if peer.fingerprint} · <span class="mono">{peer.fingerprint}</span>{/if}
                </span>
              </span>
              <button class="quiet" onclick={() => pickDiscovered(peer)}>
                {t("配对")}
              </button>
            </div>
          {/each}
        </div>
      {:else if scannedOnce && !discovering}
        <p class="hint">
          {t("未发现附近设备，可手动输入地址配对")}
        </p>
      {/if}
    </section>

    <section class="sec" aria-labelledby="sync-peers" use:focusPeers>
      <div class="sec-head">
        <h2 id="sync-peers">{t("已配对设备")}</h2>
        {#if statusView.enabled && statusView.peers.length > 0}
          <button
            class="head-action"
            type="button"
            disabled={lanSync.probing || busy}
            onclick={() => void refreshLanPresence()}
          >
            {lanSync.probing ? t("检测中…") : t("刷新")}
          </button>
        {/if}
      </div>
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
          {#if device.windowsNative && peer.platform !== "windows"}
            <LibraryGrants peer={peer.deviceId} name={peer.deviceName} initial={nav.visit.shareGame} />
          {:else if !device.windowsNative && peer.platform === "windows"}
            <SharedLibrary peer={peer.deviceId} name={peer.deviceName} />
          {/if}
        {/each}
      {/if}
    </section>

    <section class="sec" aria-labelledby="sync-cloud">
      <div class="sec-head">
        <div class="sec-title-group">
          <h2 id="sync-cloud">{t("云端同步")}</h2>
          {#if cloudView?.enabled && cloudSync.health !== "unknown" && cloudSync.health !== "disabled"}
            <span
              class="health-badge"
              class:ok={cloudSync.health === "connected"}
              class:warn={cloudSync.health === "offline" && cloudSync.pending.length > 0}
              class:danger={cloudSync.health === "auth_error"}
              title={cloudSync.lastError ?? undefined}
            >
              <span
                class="status-dot"
                class:ok={cloudSync.health === "connected"}
                class:warn={cloudSync.health === "offline" && cloudSync.pending.length > 0}
                class:danger={cloudSync.health === "auth_error"}
                class:muted={cloudSync.health === "checking" || (cloudSync.health === "offline" && cloudSync.pending.length === 0)}
                aria-hidden="true"
              ></span>
              <span>
                {#if cloudSync.health === "checking"}
                  {t("检测中…")}
                {:else if cloudSync.health === "connected"}
                  {t("已连接")}
                {:else if cloudSync.health === "auth_error"}
                  {t("凭据异常")}
                {:else}
                  {t("离线")}
                {/if}
              </span>
            </span>
          {/if}
        </div>
        {#if cloudView?.enabled}
          <button
            class="head-action"
            type="button"
            disabled={cloudSync.probing || busy}
            onclick={() => void refreshCloudHealth()}
          >
            {cloudSync.probing ? t("检测中…") : t("刷新")}
          </button>
        {/if}
      </div>
      {#if liveCloudView?.enabled && cloudSync.pending.length > 0}
        {@const hasDangerPending = cloudSync.pending.some((p) => p.reason === "auth" || p.reason === "conflict")}
        {@const canRetryNow = hasRetryablePending(cloudSync.pending, true)}
        {@const firstConflict = cloudSync.pending.find((p) => p.reason === "conflict")}
        <div class="row pending-row" transition:unfold>
          <span class="t pending-label">
            <span class="status-dot" class:danger={hasDangerPending} class:warn={!hasDangerPending} aria-hidden="true"></span>
            <span>{t("{0} 项待上传", cloudSync.pending.length)}</span>
          </span>
          {#if canRetryNow}
            <button
              class="quiet"
              disabled={busy || cloudSync.retrying}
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
      {/if}
      <div class="row cloud-service">
        {#if liveCloudView?.enabled && liveCloudView.lastSyncedAt}
          <span class="t two">
            <span>{t("云端服务")}</span>
            <span class="meta">{t("最近同步 {0}", formatSaveTime(liveCloudView.lastSyncedAt))}</span>
          </span>
        {:else}
          <span class="t">{t("云端服务")}</span>
        {/if}
        <SettingsSeg
          variant={device.phone ? "phone" : "page"}
          label={t("云端服务")}
          value={cloudKind}
          onpick={(v) => {
            passphraseError = false;
            cloudKind = v as "none" | "webDav" | "s3";
            error = "";
            notice = "";
          }}
          options={[
            { value: "none", label: t("选项|关闭") },
            { value: "webDav", label: "WebDAV" },
            { value: "s3", label: t("S3 兼容") },
          ]}
        />
      </div>

      {#if cloudView?.plaintextCredentials && (cloudView.hasPassword || cloudView.hasSecretKey || cloudView.hasPassphrase)}
        <p class="alert">{t("本机凭据当前以明文保存在应用私有目录中。")}</p>
      {/if}
      <div class="toolbar">
        {#if cloudView?.enabled}
          <button
            class="quiet"
            disabled={busy}
            onclick={() => {
              exportingCloud = !exportingCloud;
              if (exportingCloud) closeImportCloud();
              else closeExportCloud();
              error = "";
            }}
          >
            {exportingCloud ? t("收起") : t("导出配置…")}
          </button>
        {/if}
        <button
          class="quiet"
          disabled={busy}
          onclick={() => {
            importingCloud = !importingCloud;
            if (importingCloud) closeExportCloud();
            else closeImportCloud();
            error = "";
          }}
        >
          {importingCloud ? t("收起") : t("导入配置…")}
        </button>
      </div>

      {#if exportingCloud}
        <div class="pair-card">
          <div class="pair-title">{t("导出云端配置")}</div>
          <div class="form-row">
            <span class="meta">{t("传输保护码（可选）")}</span>
            <div class="inline-form">
              <input
                class="field mono"
                type="text"
                placeholder={t("经聊天软件发送时建议填写")}
                bind:value={exportProtectCode}
                oninput={() => (exportedBundle = "")}
              />
              <button class="quiet" type="button" onclick={fillRandomProtectCode}>
                {t("随机 6 位码")}
              </button>
            </div>
          </div>
          {#if exportedBundle}
            <textarea
              class="field mono bundle-box"
              rows="3"
              readonly
              value={exportedBundle}
              onclick={(e) => (e.currentTarget as HTMLTextAreaElement).select()}
            ></textarea>
          {/if}
          <div class="pair-acts">
            <button class="primary" disabled={busy} onclick={() => void copyCloudBundle()}>
              {t("复制配置")}
            </button>
            <button class="quiet" disabled={busy} onclick={closeExportCloud}>
              {t("关闭")}
            </button>
          </div>
        </div>
      {/if}

      {#if importingCloud}
        <div class="pair-card">
          <div class="pair-title">{t("导入云端配置")}</div>
          <div class="form-stack">
            <label class="form-row">
              <span class="meta">{t("配置内容")}</span>
              <textarea
                class="field mono bundle-box"
                rows="3"
                placeholder="hitode-cloud://..."
                bind:value={importBundleText}
              ></textarea>
            </label>
            {#if importNeedsCode}
              <label class="form-row">
                <span class="meta">{t("传输保护码")}</span>
                <input
                  class="field mono"
                  type="text"
                  placeholder={t("输入导出时设置的保护码")}
                  bind:value={importProtectCode}
                  onkeydown={(e) => {
                    if (e.key === "Enter") void submitImportCloud();
                  }}
                />
              </label>
            {/if}
          </div>
          <div class="pair-acts">
            <button
              class="primary"
              disabled={busy || !importBundleText.trim() || (importNeedsCode && !importProtectCode.trim())}
              onclick={() => void submitImportCloud()}
            >
              {t("导入并保存")}
            </button>
            <button class="quiet" disabled={busy} onclick={closeImportCloud}>
              {t("取消")}
            </button>
          </div>
        </div>
      {/if}

      {#if cloudKind !== "none"}
        <div class="pair-card">
          {#if cloudKind === "webDav"}
            <div class="form-stack">
              <label class="form-row">
                <span class="meta">{t("WebDAV 地址")}</span>
                <input
                  class="field"
                  type="url"
                  placeholder="https://dav.example.com/hitode/"
                  bind:value={davUrl}
                />
              </label>
              <div class="form-grid">
                <label class="form-row">
                  <span class="meta">{t("用户名")}</span>
                  <input class="field" type="text" autocomplete="username" bind:value={davUser} />
                </label>
                <label class="form-row">
                  <span class="meta">{t("密码或应用专用密码")}</span>
                  <input
                    class="field"
                    type="password"
                    autocomplete="current-password"
                    placeholder={cloudView?.hasPassword && sameSavedCloudBackend ? t("已保存（留空保持不变）") : ""}
                    bind:value={davPass}
                  />
                </label>
              </div>
            </div>
            <div class="row compact">
              <span class="t">{t("允许非 HTTPS 连接")}</span>
              <SettingsSwitch
                touch={device.touch}
                label={t("允许非 HTTPS 连接")}
                checked={davAllowHttp}
                onchange={(v) => (davAllowHttp = v)}
              />
            </div>
          {:else if cloudKind === "s3"}
            <div class="form-stack">
              <label class="form-row">
                <span class="meta">{t("Endpoint 地址")}</span>
                <input
                  class="field"
                  type="url"
                  placeholder="https://<account>.r2.cloudflarestorage.com"
                  bind:value={s3Endpoint}
                />
              </label>
              <div class="form-grid">
                <label class="form-row">
                  <span class="meta">Bucket</span>
                  <input class="field" type="text" placeholder="hitode-saves" bind:value={s3Bucket} />
                </label>
                <label class="form-row">
                  <span class="meta">Region</span>
                  <input class="field" type="text" placeholder="auto" bind:value={s3Region} />
                </label>
              </div>
              <label class="form-row">
                <span class="meta">{t("目录前缀（可选）")}</span>
                <input class="field" type="text" placeholder="saves" bind:value={s3Prefix} />
              </label>
              <div class="form-grid">
                <label class="form-row">
                  <span class="meta">Access Key ID</span>
                  <input class="field mono" type="text" bind:value={s3AccessKey} />
                </label>
                <label class="form-row">
                  <span class="meta">Secret Access Key</span>
                  <input
                    class="field mono"
                    type="password"
                    placeholder={cloudView?.hasSecretKey && sameSavedCloudBackend ? t("已保存（留空保持不变）") : ""}
                    bind:value={s3SecretKey}
                  />
                </label>
              </div>
            </div>
            <div class="row compact">
              <span class="t">{t("路径风格地址（Path-Style）")}</span>
              <SettingsSwitch
                touch={device.touch}
                label={t("路径风格地址（Path-Style）")}
                checked={s3PathStyle}
                onchange={(v) => (s3PathStyle = v)}
              />
            </div>
            <div class="row compact">
              <span class="t">{t("允许非 HTTPS 连接")}</span>
              <SettingsSwitch
                touch={device.touch}
                label={t("允许非 HTTPS 连接")}
                checked={s3AllowHttp}
                onchange={(v) => (s3AllowHttp = v)}
              />
            </div>
          {/if}

          <div class="row compact">
            {#if cloudEncrypt}
              <span class="t two">
                <span>{t("端到端加密")}</span>
                <span class="meta">{t("忘记口令无法恢复云端存档")}</span>
              </span>
            {:else}
              <span class="t">{t("端到端加密")}</span>
            {/if}
            <SettingsSwitch
              touch={device.touch}
              label={t("端到端加密")}
              checked={cloudEncrypt}
              onchange={(v) => { cloudEncrypt = v; passphraseError = false; }}
            />
          </div>

          {#if cloudEncrypt}
            <div class="form-row">
              <div class="field-head">
                <label class="meta" for="cloud-e2ee-passphrase">{t("加密口令")}</label>
                <div class="field-links">
                  {#if passphraseLocked}
                    <button class="link-btn" type="button" onclick={() => void togglePassphraseView()}>
                      {revealedPassphrase ? t("隐藏") : t("查看")}
                    </button>
                    <button class="link-btn" type="button" onclick={() => void copyPassphrase()}>
                      {t("复制")}
                    </button>
                    <button
                      class="link-btn"
                      type="button"
                      onclick={() => {
                        editingPassphrase = true;
                        revealedPassphrase = null;
                        cloudPassphrase = "";
                        showPassphrase = false;
                      }}
                    >
                      {t("重新输入")}
                    </button>
                  {:else}
                    {#if canGeneratePassphrase}
                      <button class="link-btn" type="button" onclick={() => void generateKey()}>
                        {t("随机生成")}
                      </button>
                    {/if}
                    {#if cloudPassphrase.length > 0}
                      <button class="link-btn" type="button" onclick={() => void togglePassphraseView()}>
                        {showPassphrase ? t("隐藏") : t("查看")}
                      </button>
                      <button class="link-btn" type="button" onclick={() => void copyPassphrase()}>
                        {t("复制")}
                      </button>
                    {/if}
                    {#if editingPassphrase && cloudView?.hasPassphrase && sameSavedCloudBackend}
                      <button
                        class="link-btn"
                        type="button"
                        onclick={() => {
                          editingPassphrase = false;
                          cloudPassphrase = "";
                          showPassphrase = false;
                        }}
                      >
                        {t("取消")}
                      </button>
                    {/if}
                  {/if}
                </div>
              </div>
              {#if passphraseLocked}
                <div class="saved-key" class:mono={Boolean(revealedPassphrase)} class:muted={!revealedPassphrase}>
                  {revealedPassphrase ?? t("已保存")}
                </div>
              {:else}
                <input
                  id="cloud-e2ee-passphrase"
                  bind:this={passphraseField}
                  aria-invalid={passphraseError}
                  aria-describedby={passphraseError ? "cloud-key-error" : undefined}
                  oninput={() => (passphraseError = false)}
                  name="hitode-e2ee-passphrase"
                  class="field"
                  class:mono={showPassphrase}
                  type={showPassphrase ? "text" : "password"}
                  autocomplete="new-password"
                  placeholder={
                    sameSavedCloudBackend && cloudView?.knownRepoId
                      ? t("输入该仓库原有的加密口令")
                      : t("输入或随机生成加密口令")
                  }
                  bind:value={cloudPassphrase}
                />
                {#if passphraseError}
                  <p class="alert" id="cloud-key-error" role="alert">{t("开启端到端加密前，请输入加密口令")}</p>
                {/if}
              {/if}
            </div>
          {/if}

          <div class="row compact">
            <span class="t">{t("启动游戏前自动检查云端")}</span>
            <SettingsSwitch
              touch={device.touch}
              label={t("启动游戏前自动检查云端")}
              checked={cloudAutoLaunch}
              onchange={(v) => (cloudAutoLaunch = v)}
            />
          </div>
          <div class="row compact last">
            <span class="t">{t("退出游戏后自动上传到云端")}</span>
            <SettingsSwitch
              touch={device.touch}
              label={t("退出游戏后自动上传到云端")}
              checked={cloudAutoExit}
              onchange={(v) => (cloudAutoExit = v)}
            />
          </div>

          <div class="pair-acts">
            <button class="primary" disabled={busy || testingCloud} onclick={() => void saveCloudSettings()}>
              {t("保存配置")}
            </button>
            <button class="quiet" disabled={busy || testingCloud} onclick={() => void testCloud()}>
              {testingCloud ? t("正在测试…") : t("测试连接")}
            </button>
            {#if cloudView?.enabled || cloudView?.backend.kind !== "none"}
              <button class="quiet" disabled={busy || testingCloud} onclick={confirmClearCloud}>
                {t("清除配置")}
              </button>
            {/if}
          </div>
        </div>
      {:else if cloudView?.enabled}
        <div class="toolbar">
          <button class="primary" disabled={busy} onclick={() => void saveCloudSettings()}>
            {t("保存并关闭云端同步")}
          </button>
        </div>
      {/if}
    </section>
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
  h3 {
    margin: 12px 0 4px;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
  }
  .sec {
    display: flex;
    flex-direction: column;
  }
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
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .head-action {
    all: unset;
    font-size: 12px;
    color: var(--fg3);
    cursor: pointer;
    padding: 2px 6px;
    margin: -2px -6px;
    border-radius: 6px;
    white-space: nowrap;
  }
  .head-action:hover:not(:disabled) {
    color: var(--fg);
    background: var(--hover);
  }
  .head-action:disabled {
    opacity: 0.45;
    cursor: default;
  }
  .head-action:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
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
    min-height: 54px;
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
    font-size: 14px;
    color: var(--fg);
  }
  .cloud-service { flex-wrap: wrap; }
  .cloud-service .t { flex-basis: auto; overflow-wrap: anywhere; }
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
  .pair-head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 8px;
    flex-wrap: wrap;
  }
  .pair-title {
    font-size: 13.5px;
    font-weight: 500;
    color: var(--fg);
  }
  .pair-code {
    font-size: 26px;
    font-weight: 600;
    letter-spacing: 0.12em;
    color: var(--fg);
    padding: 8px 0 2px;
    user-select: all;
  }
  .pair-qr {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 16px;
    margin: 0;
  }
  .pair-qr img {
    max-width: 100%;
    height: auto;
    border-radius: 8px;
    image-rendering: pixelated;
  }
  .pair-qr figcaption {
    flex: 1 1 14em;
    line-height: 1.6;
  }
  .pair-addrs {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 6px;
  }
  .addr-pill {
    padding: 3px 8px;
    border-radius: 6px;
    background: var(--field);
    font-size: 12px;
    color: var(--fg2);
    user-select: all;
  }
  .pair-acts {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }
  .inline-form {
    flex: 1;
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }
  .form-stack {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .form-row {
    display: flex;
    flex-direction: column;
    gap: 5px;
    min-width: 0;
  }
  .form-grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(210px, 1fr));
    gap: 10px;
  }
  .row.compact {
    min-height: 46px;
    padding: 4px 0;
  }
  .row.compact.last {
    border-bottom: none;
  }
  .field {
    width: 100%;
    min-width: 0;
    height: 36px;
    padding: 0 11px;
    border-radius: 8px;
    border: 1px solid var(--line);
    background: var(--bg);
    color: var(--fg);
    font-size: 13.5px;
    box-sizing: border-box;
    outline: none;
  }
  .inline-form .field {
    flex: 1 1 200px;
    width: auto;
  }
  .field:focus {
    border-color: var(--accent);
  }
  .field-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
  }
  .field-links {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .link-btn {
    padding: 0;
    border: 0;
    background: none;
    color: var(--accent);
    font-size: 12px;
    cursor: pointer;
    line-height: 1.4;
  }
  .link-btn:hover {
    text-decoration: underline;
  }
  .saved-key {
    min-height: 36px;
    padding: 8px 10px;
    border-radius: 8px;
    background: var(--field);
    color: var(--fg);
    font-size: 13px;
    letter-spacing: 0.04em;
    user-select: all;
    word-break: break-all;
    box-sizing: border-box;
    display: flex;
    align-items: center;
  }
  .saved-key.muted {
    color: var(--fg3);
    letter-spacing: normal;
    user-select: none;
  }
  .bundle-box {
    height: auto;
    min-height: 68px;
    padding: 8px 10px;
    resize: vertical;
    font-size: 12px;
    line-height: 1.45;
    word-break: break-all;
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
    height: 32px;
    padding: 0 13px;
    border-radius: 16px;
    font-size: 13px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    white-space: nowrap;
  }
  :global(:root[data-device="phone"]) .quiet,
  :global(:root[data-device="phone"]) .primary {
    height: 36px;
    border-radius: 18px;
    font-size: 14px;
  }
</style>
