<script lang="ts">
  import { onMount } from "svelte";
  import { preview } from "../lib/bridge";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import { storageSize } from "../lib/storage";
  import { wineEnv } from "../lib/wine-env.svelte";

  const visible = $derived(device.gameView || preview);

  onMount(() => {
    if (visible) void wineEnv.refresh().catch(console.error);
  });
</script>

{#if visible}
  <div class="row">
    <span class="t">
      <span>{t("Wine 环境")}</span>
      {#if wineEnv.status?.pendingReset.length}
        <span class="badge">{t("待重启执行")}</span>
      {/if}
    </span>
    {#if wineEnv.measured && wineEnv.status}
      <span class="size">{storageSize(wineEnv.status.totalBytes)}</span>
    {/if}
    <button class="quiet" aria-label={t("Wine 环境")} onclick={() => nav.go({ name: "wine-env" })}>{t("打开")}</button>
  </div>
{/if}

<style>
  .row {
    min-height: var(--row-height);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    border-bottom: 1px solid var(--line);
  }
  .size {
    margin-left: auto;
    color: var(--fg3);
    font-size: 13px;
    font-variant-numeric: tabular-nums;
    white-space: nowrap;
  }
  .t {
    overflow-wrap: anywhere;
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
    font-size: var(--row-size);
    color: var(--fg);
  }
  .badge {
    padding: 2px 8px;
    border-radius: 999px;
    background: var(--field);
    color: var(--fg2);
    font-size: 11px;
  }
  .quiet {
    box-sizing: border-box;
    height: var(--action-height);
    padding: 0 var(--action-padding);
    display: flex;
    align-items: center;
    border-radius: var(--radius-pill);
    font-size: var(--action-size);
    white-space: nowrap;
  }
</style>
