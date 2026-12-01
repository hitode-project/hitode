<script lang="ts">
  import { onMount } from "svelte";
  import Icon from "../components/Icon.svelte";
  import PhoneSettingsHeader from "../components/PhoneSettingsHeader.svelte";
  import SettingsSeg from "../components/SettingsSeg.svelte";
  import SettingsSwitch from "../components/SettingsSwitch.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import { formatSaveTime } from "../lib/saves.svelte";
  import {
    clearCloudConfig,
    cloudSync,
    configureCloud,
    discoverLanPeers,
    formatPlatform,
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
  let cloudAutoLaunch = $state(true);
  let cloudAutoExit = $state(true);
  let cloudHydrated = $state(false);

  let pendingConfirm = $state<{ text: string; label: string; act: () => Promise<void> } | null>(null);

  const isUriInput = $derived(peerAddress.trim().startsWith("hitode-pair://"));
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

  onMount(() => {
    void refresh();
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

  async function confirmPending() {
    const ask = pendingConfirm;
    pendingConfirm = null;
    if (ask) await ask.act();
  }

  async function saveCloudSettings() {
    if (cloudKind !== "none" && cloudEncrypt && !cloudPassphrase.trim() && !cloudView?.hasPassphrase) {
      error = t("开启端到端加密前，请输入加密口令");
      return;
    }
    await run(async () => {
      const updated = await configureCloud(buildCloudInput());
      cloudView = updated;
      hydrateCloudForm(updated);
      davPass = "";
      s3SecretKey = "";
      cloudPassphrase = "";
    }, cloudKind === "none" ? t("已关闭云端同步") : t("已保存云端同步配置"));
  }

  async function testCloud() {
    if (testingCloud || busy || cloudKind === "none") return;
    testingCloud = true;
    error = "";
    notice = "";
    try {
      const res = await testCloudConnection(buildCloudInput());
      if (!res.repoExisted) {
        notice = t("连接成功 · 尚未初始化同步仓库（保存后首次同步将创建）");
      } else if (res.repoEncrypted) {
        notice = t("连接成功 · 端到端加密仓库（{0} 台设备）", res.deviceCount);
      } else {
        notice = t("连接成功 · 未加密仓库（{0} 台设备）", res.deviceCount);
      }
    } catch (e) {
      error = String(e);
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
          hydrateCloudForm(cleared);
        }, t("已清除云端同步配置")),
    };
  }
</script>

{#if device.phone}<PhoneSettingsHeader />{/if}
<main class="scroll wrap">
  <div class="page">
    {#if !device.phone}
      <button class="quiet back" onclick={() => { if (!nav.requestBack()) nav.back(); }}>
        <Icon name="chevron-left" size={15} />
        {t("返回")}
      </button>
    {/if}

    <div class="head">
      <h1>{t("存档同步")}</h1>
      {#if statusView}
        <span class="sub mono">{statusView.fingerprint}</span>
      {/if}
    </div>

    {#if error}
      <p class="alert" role="alert">{error}</p>
    {/if}
    {#if notice}
      <p class="status" role="status">{notice}</p>
    {/if}

    {#if pendingConfirm}
      <div class="confirm-bar" role="alertdialog" aria-label={t("确认操作")}>
        <span class="confirm-text">{pendingConfirm.text}</span>
        <div class="confirm-acts">
          <button class="quiet" disabled={busy} onclick={() => (pendingConfirm = null)}>
            {t("取消")}
          </button>
          <button
            class="primary destructive-button"
            disabled={busy}
            onclick={() => void confirmPending()}
          >
            {pendingConfirm.label}
          </button>
        </div>
      </div>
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
      </section>

      <section class="sec" aria-labelledby="sync-lan">
        <h2 id="sync-lan">{t("局域网同步")}</h2>
        <div class="row">
          <span class="t two">
            <span>{t("启用局域网同步")}</span>
            <span class="meta">
              {#if statusView.listening && statusView.port}
                {t("端到端加密 · 正在监听端口 {0}", statusView.port)}
              {:else if statusView.enabled}
                {t("配对设备后自动在同一 Wi-Fi 下加密同步")}
              {:else}
                {t("已关闭，不会监听局域网连接")}
              {/if}
            </span>
          </span>
          <SettingsSwitch
            touch={device.touch}
            label={t("启用局域网同步")}
            checked={statusView.enabled}
            onchange={(v) => void toggleEnabled(v)}
          />
        </div>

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
            {addingPeer ? t("收起添加") : t("添加设备…")}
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
                  placeholder="192.168.1.10:54321 或 hitode-pair://v1?..."
                  bind:value={peerAddress}
                />
              </label>
              {#if !isUriInput}
                <label class="form-row">
                  <span class="meta">{t("8 位配对码")}</span>
                  <input
                    class="field mono"
                    type="text"
                    placeholder="XXXX-XXXX"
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
              <div class="row">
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
            {t("未发现新的局域网设备。如果路由器开启了 AP 隔离，可直接输入对方 IP 与端口配对。")}
          </p>
        {/if}
      </section>

      <section class="sec" aria-labelledby="sync-peers">
        <h2 id="sync-peers">{t("已配对设备")}</h2>
        {#if statusView.peers.length === 0}
          <p class="empty">
            {t("还没有已配对的设备。在同一 Wi-Fi 下配对 Mac、iPhone 或 Android 设备，无需账号即可加密同步存档。")}
          </p>
        {:else}
          {#each statusView.peers as peer (peer.deviceId)}
            <div class="row">
              <span class="t two">
                <span>{peer.deviceName}</span>
                <span class="meta">
                  {formatPlatform(peer.platform)} · <span class="mono">{peer.fingerprint}</span>
                  {#if peer.lastSeenAt} · {t("最近连接 {0}", formatSaveTime(peer.lastSeenAt))}{/if}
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
          {/each}
        {/if}
      </section>

      <section class="sec" aria-labelledby="sync-cloud">
        <h2 id="sync-cloud">{t("云端同步")}</h2>
        <div class="row">
          <span class="t two">
            <span>{t("云端服务")}</span>
            <span class="meta">
              {#if cloudView?.enabled && cloudView.lastSyncedAt}
                {t("最近同步 {0}", formatSaveTime(cloudView.lastSyncedAt))}
              {:else}
                {t("支持 WebDAV 与 S3 兼容对象存储")}
              {/if}
            </span>
          </span>
          <SettingsSeg
            variant={device.phone ? "phone" : "page"}
            label={t("云端服务")}
            value={cloudKind}
            onpick={(v) => {
              cloudKind = v as "none" | "webDav" | "s3";
              error = "";
              notice = "";
            }}
            options={[
              { value: "none", label: t("关闭") },
              { value: "webDav", label: "WebDAV" },
              { value: "s3", label: t("S3 兼容") },
            ]}
          />
        </div>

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
                <span class="t two">
                  <span>{t("允许非 HTTPS 连接")}</span>
                  <span class="meta">{t("仅建议用于自建局域网 NAS")}</span>
                </span>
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
                <span class="t two">
                  <span>{t("路径风格地址（Path-Style）")}</span>
                  <span class="meta">{t("Cloudflare R2、MinIO 等兼容服务通常需要开启")}</span>
                </span>
                <SettingsSwitch
                  touch={device.touch}
                  label={t("路径风格地址（Path-Style）")}
                  checked={s3PathStyle}
                  onchange={(v) => (s3PathStyle = v)}
                />
              </div>
              <div class="row compact">
                <span class="t two">
                  <span>{t("允许非 HTTPS 连接")}</span>
                  <span class="meta">{t("仅建议用于自建局域网对象存储")}</span>
                </span>
                <SettingsSwitch
                  touch={device.touch}
                  label={t("允许非 HTTPS 连接")}
                  checked={s3AllowHttp}
                  onchange={(v) => (s3AllowHttp = v)}
                />
              </div>
            {/if}

            <div class="row compact">
              <span class="t two">
                <span>{t("端到端加密")}</span>
                <span class="meta">
                  {t("默认开启。存档在本机加密后再上传，请务必牢记口令，忘记后无法找回。")}
                </span>
              </span>
              <SettingsSwitch
                touch={device.touch}
                label={t("端到端加密")}
                checked={cloudEncrypt}
                onchange={(v) => (cloudEncrypt = v)}
              />
            </div>

            {#if cloudEncrypt}
              <label class="form-row">
                <span class="meta">{t("加密口令")}</span>
                <input
                  class="field"
                  type="password"
                  placeholder={cloudView?.hasPassphrase ? t("已保存（留空保持不变）") : t("输入所有设备共用的加密口令")}
                  bind:value={cloudPassphrase}
                />
              </label>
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
  </div>
</main>

<style>
  .wrap {
    flex: 1 1 0;
    min-height: 0;
    overflow: auto;
  }
  .page {
    max-width: 640px;
    margin: 0 auto;
    padding: 20px 24px calc(40px + var(--safe-bottom));
    display: flex;
    flex-direction: column;
    gap: 22px;
  }
  :global(:root[data-device="phone"]) .page {
    padding: 8px 18px calc(32px + var(--safe-bottom));
  }
  .back {
    align-self: flex-start;
    margin-left: -8px;
    display: inline-flex;
    align-items: center;
    gap: 4px;
  }
  .head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 12px;
  }
  h1 {
    margin: 0;
    font-size: 20px;
    font-weight: 600;
  }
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
  .sub {
    font-size: 12px;
    color: var(--fg3);
  }
  .sec {
    display: flex;
    flex-direction: column;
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
  .confirm-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
    padding: 12px 14px;
    border-radius: 10px;
    background: var(--pop);
    border: 1px solid var(--line);
  }
  .confirm-text {
    font-size: 13px;
    color: var(--fg);
    flex: 1 1 200px;
  }
  .confirm-acts {
    display: flex;
    gap: 8px;
  }
  .destructive-button {
    background: var(--danger);
  }
  :global(:root[data-theme="dark"]) .destructive-button {
    color: var(--bg);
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
