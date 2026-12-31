<script lang="ts">
  import { nav } from "../lib/nav.svelte";
  import { onMount, tick } from "svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import { inTauri } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { unfold } from "../lib/transitions";
  import { revealControl } from "../lib/reduced-motion";
  import { pairingLink, pairingQr, scannedPairingLink } from "../lib/pairing-qr";
  import {
    discoverLanPeers, formatPlatform, incomingPairing, lanSync, pairLanPeer, scanPairingQr,
    setLanSyncEnabled, startLanPairing, stopLanPairing, type DiscoveredPeer, type LanStatusView,
  } from "../lib/save-sync.svelte";

  let { statusView, hosting, busy = $bindable() }: { statusView: LanStatusView; hosting: boolean; busy: boolean } = $props();
  let toolbar = $state<HTMLElement>();
  onMount(() => {
    if (nav.visit.onboarding) {
      delete nav.visit.onboarding;
      revealControl(toolbar?.querySelector("button.primary"));
    }
  });
  let error = $state("");
  let notice = $state("");
  let discovering = $state(false);
  const canScan = $derived(device.platform === "android" || device.platform === "ios" || (!inTauri && device.phone));
  let scanHint = $state("");
  let failedPair = $state(false);
  let addingPeer = $state(false);
  let codeField = $state<HTMLInputElement>();
  let addressField = $state<HTMLInputElement>();
  let pairButton = $state<HTMLButtonElement>();
  let pasteError = $state("");
  let peerAddress = $state("");
  let peerCode = $state("");
  let discovered = $state<DiscoveredPeer[]>([]);
  let scannedOnce = $state(false);
  const previewLink = $derived(pairingLink(peerAddress));
  const isUriInput = $derived(peerAddress.trim().startsWith("hitode-pair://"));
  const unpairedDiscovered = $derived(
    discovered.filter(
      (d) =>
        !statusView.peers.some(
          (p) => p.deviceId === d.deviceId || (p.lastAddr && p.lastAddr === d.addr),
        ),
    ),
  );

  async function run(work: () => Promise<void>) {
    if (busy) return;
    busy = true;
    lanSync.invalidateStatus();
    error = notice = "";
    try {
      await work();
      await lanSync.refresh();
    } catch (e) {
      error = String(e);
    } finally {
      busy = false;
    }
  }

  const qrUri = $derived(device.platform === "macos" || device.windowsNative ? statusView.pairing?.uri : null);
  const expiresAt = $derived(statusView.pairing?.expiresAt);

  // A desktop pairing window can close early on a successful handshake or
  // lockout. Refresh only LAN status while it is open. Keep the original
  // deadline independent of the connection and of any in-flight refresh.
  $effect(() => {
    if (!expiresAt) return;
    const desktop = device.windowsNative || device.platform === "macos";
    let polling = false;
    const poll = desktop ? setInterval(async () => {
      if (busy || polling || document.hidden) return;
      polling = true;
      try {
        await lanSync.refresh();
      } catch {
        // The local expiry timer still applies when the host is unavailable.
      } finally {
        polling = false;
      }
    }, 2000) : undefined;
    const waitMs = desktop ? Math.max(0, expiresAt - Date.now()) : Math.max(250, expiresAt - Date.now() + 250);
    const timer = setTimeout(() => {
      if (desktop && lanSync.status) lanSync.status.pairing = null;
      void lanSync.refresh().catch((e) => error = String(e));
    }, waitMs);
    return () => {
      clearInterval(poll);
      clearTimeout(timer);
    };
  });

  async function toggleEnabled(enabled: boolean) {
    await run(async () => {
      await setLanSyncEnabled(enabled);
      if (!enabled && device.windowsNative && lanSync.status) lanSync.status.pairing = null;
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
      if (device.windowsNative && lanSync.status) lanSync.status.pairing = null;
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

  function showLink(uri: string) {
    if (!scannedPairingLink(uri)) return false;
    peerAddress = uri;
    peerCode = pasteError = error = notice = scanHint = "";
    failedPair = false;
    addingPeer = true;
    return true;
  }

  $effect(() => {
    if (busy || !incomingPairing.uri) return;
    const uri = incomingPairing.uri;
    incomingPairing.uri = null;
    // External apps can only prepare a confirmation, never submit a pairing.
    if (showLink(uri)) void tick().then(() => revealControl(pairButton));
  });

  async function scanCode() {
    if (busy) return;
    busy = true;
    scanHint = "";
    try {
      const result = await scanPairingQr();
      if (result.status === "cancelled") return;
      if (result.status === "denied") {
        scanHint = t("未获得相机权限，请在系统设置中开启相机权限，或使用附近发现与 8 位配对码配对。");
      } else if (result.status === "unavailable") {
        scanHint = t("当前设备没有可用相机，请使用扫描附近设备或手动输入配对码。");
        addingPeer = true;
        void scanNearby(true);
      } else if (result.status === "scanned" && showLink(result.uri)) {
        busy = false;
        await submitPair();
        if (failedPair) revealControl(pairButton);
      }
    } catch {
      scanHint = t("无法扫码，请重试或手动配对。");
    } finally {
      busy = false;
    }
  }

  async function scanNearby(quiet = false) {
    if (discovering) return;
    discovering = true;
    scannedOnce = true;
    if (!quiet) error = notice = "";
    try {
      discovered = await discoverLanPeers(1200);
      if (!quiet) await lanSync.refresh();
    } catch (e) {
      if (!quiet) error = String(e);
    } finally {
      discovering = false;
    }
  }

  async function pastePairing() {
    pasteError = "";
    try {
      const parsed = pairingLink(await navigator.clipboard.readText());
      if (!parsed) {
        pasteError = t("剪贴板中没有有效的配对链接。");
        addressField?.focus();
        return;
      }
      showLink(parsed.uri);
      await tick();
      revealControl(pairButton);
    } catch {
      pasteError = t("无法读取有效文本，请手动粘贴。");
      addressField?.focus();
    }
  }

  async function pickDiscovered(peer: DiscoveredPeer) {
    pasteError = "";
    addingPeer = true;
    failedPair = false;
    peerAddress = peer.addr;
    peerCode = "";
    notice = "";
    error = "";
    await tick();
    revealControl(codeField);
  }

  async function submitPair() {
    const addr = previewLink?.uri ?? peerAddress.trim();
    const code = peerCode.trim();
    if (!addr) return;
    if (!isUriInput && !code) {
      error = t("请输入另一台设备上显示的 8 位配对码");
      return;
    }
    failedPair = false;
    await run(async () => {
      const paired = await pairLanPeer(addr, code).catch((cause) => {
        failedPair = true;
        throw cause;
      });
      addingPeer = false;
      peerAddress = "";
      peerCode = "";
      notice = t("已配对「{0}」", paired.deviceName);
    });
    if (!error) void lanSync.probe(true);
  }
</script>

<section class="sec" aria-labelledby="sync-lan">
  <h2 id="sync-lan">{t("局域网同步")}</h2>
  <div class="row">
    <span class="t">{t("启用局域网同步")}</span>
    <SettingsSwitch
      touch={device.touch}
      label={t("启用局域网同步")}
      disabled={busy}
      checked={statusView.enabled}
      onchange={(v) => void toggleEnabled(v)}
    />
  </div>
  <p class="meta">{hosting
    ? t("仅与可信设备配对，对方可读写托管存档并下载共享游戏。")
    : t("仅与可信设备配对，Windows 会共享兼容游戏并允许下载。")}</p>

  <div class="toolbar" bind:this={toolbar}>
    {#if canScan}
      <button class="primary scan-qr" disabled={busy} onclick={scanCode}>
        <svg aria-hidden="true" width="20" height="20" viewBox="0 0 24 24" fill="none"
          stroke="currentColor" stroke-width="2" stroke-linejoin="round">
          <path d="M3 7h4l2-3h6l2 3h4v13H3z" />
          <circle cx="12" cy="13" r="4" />
        </svg>
        {t("扫码配对")}
      </button>
    {/if}
    {#if statusView.pairing}
      <button class="quiet" disabled={busy} onclick={() => void closePairingCode()}>
        {t("停止配对")}
      </button>
    {:else}
      <button class={canScan ? "quiet" : "primary"} disabled={busy} onclick={() => void openPairingCode()}>
        {t("显示配对码")}
      </button>
    {/if}
    <button
      class="quiet"
      disabled={busy}
      onclick={() => {
        addingPeer = !addingPeer;
        pasteError = "";
        failedPair = false;
        if (addingPeer) {
          if (!scannedOnce && !discovered.length) void scanNearby(true);
          void tick().then(() => revealControl(addressField));
        }
        error = "";
      }}
    >
      {addingPeer ? t("收起") : t("添加设备…")}
    </button>
    <button class="quiet" disabled={discovering || busy} onclick={() => void scanNearby()}>
      {discovering ? t("正在扫描…") : t("扫描附近设备")}
    </button>
  </div>

  {#if error}
    <p class="alert" role="alert">
      {#if failedPair}{t("配对失败，请确认两台设备在同一局域网内，且配对码仍然有效。")}<br />{/if}
      {error}
    </p>
  {/if}
  {#if notice}<p class="status" role="status">{notice}</p>{/if}
  {#if scanHint}<p class="alert" role="alert">{scanHint}</p>{/if}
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
                <figcaption class="meta">{t("用另一台设备的 Hitode 或系统相机扫码。")}</figcaption>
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
            onclick={() => void copyPairingUri(statusView.pairing!.uri!)}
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
      <div class="pair-head">
        <div class="pair-title">{t("配对局域网设备")}</div>
        <button class="quiet" disabled={busy} onclick={pastePairing}>{t("粘贴配对链接")}</button>
      </div>
      {#if pasteError}<p class="alert" role="alert">{pasteError}</p>
      {:else if previewLink}
        <div class="meta link-preview" role="status">
          {t("配对链接已就绪 · {0}", previewLink.address)}
          <div>{t("指纹")} · <span class="mono">{previewLink.fingerprint}</span></div>
        </div>
      {/if}
      <div class="form-stack">
        <label class="form-row">
          <span class="meta">{t("设备地址或配对链接")}</span>
          <input
            class="field"
            type="text"
            placeholder="192.168.1.10:54321 / hitode-pair://v2?..."
            autocomplete="off" autocapitalize="off" spellcheck="false"
            bind:this={addressField} oninput={() => { pasteError = ""; failedPair = false; }}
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
              bind:this={codeField} autocomplete="one-time-code" spellcheck="false"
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
          bind:this={pairButton}
          disabled={busy || !peerAddress.trim() || (!isUriInput && !peerCode.trim())}
          onclick={() => void submitPair()}
        >
          {failedPair ? t("重试") : t("配对")}
        </button>
        <button class="quiet" disabled={busy} onclick={() => {
          addingPeer = failedPair = false;
          peerAddress = peerCode = pasteError = error = "";
        }}>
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

<style>
  h2 {
    margin: 0 0 4px;
    font-size: var(--text-caption);
    font-weight: 500;
    color: var(--fg3);
    letter-spacing: 0.04em;
  }
  h3 {
    margin: 12px 0 4px;
    font-size: var(--text-caption);
    font-weight: 500;
    color: var(--fg3);
  }
  .sec {
    display: flex;
    flex-direction: column;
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
  .t.two {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  p.meta { margin: 0; line-height: 1.5; }
  .meta {
    font-size: var(--text-caption);
    color: var(--fg3);
  }
  .pair-acts .primary { min-height: var(--action-height-lg); }
  .scan-qr {
    min-height: var(--action-height-lg);
    display: inline-flex;
    align-items: center;
    gap: 8px;
  }
  .link-preview { overflow-wrap: anywhere; }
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
  .pair-card:focus-within { border-color: var(--accent); }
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
    font-size: var(--text-caption);
    color: var(--fg2);
    user-select: all;
  }
  .pair-acts {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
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
  .field { width: 100%; }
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
  }
</style>
