<script lang="ts">
  import { onMount } from "svelte";
  import { cloudSync, lanSync } from "../lib/save-sync.svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";

  onMount(() => {
    void Promise.all([lanSync.refresh(), cloudSync.refresh()]).catch(console.error);
  });

  const summary = $derived.by(() => {
    if (!lanSync.loaded && !cloudSync.loaded) return "";
    const parts: string[] = [];
    if (lanSync.enabled && lanSync.peerCount > 0) {
      parts.push(t("{0} 台设备", lanSync.peerCount));
    }
    if (cloudSync.enabled && cloudSync.backendLabel) {
      parts.push(cloudSync.backendLabel);
    }
    if (parts.length > 0) return parts.join(" · ");
    if (!lanSync.enabled && !cloudSync.enabled) return t("已关闭");
    return t("未配置");
  });
</script>

<div class="row">
  <span class="t">
    <span>{t("存档同步")}</span>
  </span>
  {#if summary}
    <span class="meta">{summary}</span>
  {/if}
  <button class="quiet" aria-label={t("存档同步")} onclick={() => nav.go({ name: "save-sync" })}>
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
  }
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
