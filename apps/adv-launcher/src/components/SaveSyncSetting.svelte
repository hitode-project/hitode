<script lang="ts">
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

  const dotTone = $derived.by((): "none" | "ok" | "warn" | "danger" | "muted" => {
    if (cloudSync.enabled) {
      if (
        cloudSync.health === "auth_error" ||
        cloudSync.pending.some((p) => p.reason === "auth" || p.reason === "conflict")
      ) {
        return "danger";
      }
      if (cloudSync.pending.length > 0) return "warn";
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
      if (cloudSync.health === "auth_error") {
        parts.push(`${cloudSync.backendLabel} ${t("凭据异常")}`);
      } else if (cloudSync.pending.some((p) => p.reason === "conflict")) {
        parts.push(cloudSync.backendLabel);
        parts.push(t("处理"));
      } else if (cloudSync.pending.length > 0) {
        parts.push(cloudSync.backendLabel);
        parts.push(t("{0} 项待上传", cloudSync.pending.length));
      } else if (cloudSync.health === "offline") {
        parts.push(`${cloudSync.backendLabel} ${t("离线")}`);
      } else {
        parts.push(cloudSync.backendLabel);
      }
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

<style>
  .row {
    min-height: 56px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    border-bottom: 1px solid var(--line);
  }
  .t {
    flex: 1;
    min-width: 0;
    font-size: 14px;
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
    height: 32px;
    padding: 0 12px;
    display: flex;
    align-items: center;
    border-radius: 16px;
    white-space: nowrap;
  }
  :global(:root[data-device="phone"]) .t {
    font-size: 15px;
  }
  :global(:root[data-device="phone"]) .quiet {
    height: 36px;
    border-radius: 18px;
    font-size: 14px;
  }
</style>
