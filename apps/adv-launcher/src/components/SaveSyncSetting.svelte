<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { onMount } from "svelte";
  import { cloudSync, lanSync } from "../lib/save-sync.svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";

  onMount(() => {
    void Promise.all([lanSync.refresh(), cloudSync.refresh()])
      .then(() => {
        if (cloudSync.enabled) void cloudSync.probe(false);
        if (lanSync.enabled && lanSync.peerCount > 0 && !lanSync.probed) {
          void lanSync.probe(false);
        }
      })
      .catch(console.error);
  });

  const offer = $derived(!device.windowsNative && lanSync.enabled && lanSync.computers.find(peer =>
    lanSync.isOnline(peer.deviceId) && lanSync.presence[peer.deviceId]?.offered && !lanSync.dismissedOffers[peer.deviceId]));

  const dotTone = $derived.by((): "none" | "ok" | "warn" | "danger" | "muted" => {
    if (cloudSync.enabled) {
      if (cloudSync.health === "paused") return "muted";
      if (cloudSync.attentionTone !== "none") return cloudSync.attentionTone;
      if (cloudSync.health === "connected") return "ok";
      if (cloudSync.health === "offline") return "muted";
    }
    if (lanSync.enabled && lanSync.onlineCount > 0) return "ok";
    return "none";
  });

  const summary = $derived.by(() => {
    if (!lanSync.loaded && !cloudSync.loaded) return "";
    const parts: string[] = [];
    if (lanSync.enabled && lanSync.peerCount > 0) {
      if (lanSync.probed && lanSync.onlineCount > 0) {
        parts.push(t("{0} 台在线", lanSync.onlineCount));
      } else {
        parts.push(t("{0} 台设备", lanSync.peerCount));
      }
    }
    if (cloudSync.enabled && cloudSync.backendLabel) {
      const count = cloudSync.repositories.length + 1;
      parts.push(count > 1 ? t("{0} 个存档仓库", count) : cloudSync.backendLabel);
      if (cloudSync.health === "paused") parts.push(t("已暂停"));
      else if (cloudSync.health === "auth_error") parts.push(t("凭据异常"));
      else if (cloudSync.health === "degraded") parts.push(t("部分仓库离线"));
      else if (cloudSync.health === "offline") parts.push(t("离线"));
      if (cloudSync.pending.some((p) => p.reason === "conflict")) parts.push(t("有同步冲突"));
      else if (cloudSync.pending.length > 0) parts.push(t("{0} 项待上传", cloudSync.pending.length));
    }
    if (parts.length > 0) return parts.join(" · ");
    if (!lanSync.enabled && !cloudSync.enabled) return t("已关闭");
    return t("未配置");
  });
</script>

<div class="row">
  <span class="t">
    <span>{t("存档与同步")}</span>
  </span>
  {#if summary}
    <span class="meta">
      {#if dotTone !== "none"}
        <span class="dot {dotTone}" aria-hidden="true"></span>
      {/if}
      <span>{summary}</span>
    </span>
  {/if}
  <button class="quiet" aria-label={t("存档与同步")} onclick={() => nav.go({ name: "save-sync" })}>
    {t("打开")}
  </button>
</div>

{#each lanSync.cloudOffers as peer (peer.deviceId)}
  <div class="row offer">
    <span class="t" role="status">{t("来自「{0}」的存档仓库配置与密钥等待接收", peer.deviceName)}</span>
    <button class="quiet" onclick={() => nav.go({ name: "save-sync" }, { cloudOffer: peer.deviceId })}>
      {t("查看并接收…")}
    </button>
  </div>
{/each}

{#if offer}
  {@const peer = offer}
  <div class="row offer">
    <span class="t" role="status">{t("来自 {0} 的游戏等待接收", peer.deviceName)}</span>
    <button class="quiet" onclick={() => {
      lanSync.dismissedOffers[peer.deviceId] = true;
      nav.go({ name: "network" }, { receivePeer: peer.deviceId });
    }}>{t("查看")}</button>
    <button class="quiet" onclick={() => (lanSync.dismissedOffers[peer.deviceId] = true)}>{t("隐藏")}</button>
  </div>
{/if}

<style>
  .offer .t { font-size: var(--text-body); overflow-wrap: anywhere; }
  .offer .quiet { min-height: var(--action-height-lg); }
  .offer button:first-of-type { color: var(--accent); }
  .row {
    min-height: var(--row-height);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    border-bottom: 1px solid var(--line);
  }
  .t {
    flex: 1;
    min-width: 0;
    font-size: var(--row-size);
    color: var(--fg);
  }
  .meta {
    margin-left: auto;
    color: var(--fg3);
    font-size: 13px;
    white-space: nowrap;
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }
  .dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    flex: 0 0 auto;
    background: var(--fg3);
  }
  .dot.ok { background: var(--ok); }
  .dot.warn { background: var(--warn); }
  .dot.danger { background: var(--danger); }
  .dot.muted { background: var(--fg3); opacity: 0.55; }
  .quiet {
    box-sizing: border-box;
    min-height: var(--action-height);
    height: auto;
    padding: 5px var(--action-padding);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: var(--radius-pill);
    font-size: var(--action-size);
    line-height: 1.25;
    text-align: center;
    white-space: normal;
  }
</style>
