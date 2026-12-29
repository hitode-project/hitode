<script lang="ts">
  import { onMount } from "svelte";
  import { saveOverview } from "../lib/saves.svelte";
  import { storageSize } from "../lib/storage";
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";

  onMount(() => {
    void saveOverview.refresh().catch(console.error);
  });
</script>

<div class="row">
  <span class="t">
    <span>{t("管理存档")}</span>
    {#if saveOverview.pendingTxCount > 0}
      <span class="badge warn">{t("{0} 项待恢复", saveOverview.pendingTxCount)}</span>
    {/if}
  </span>
  {#if saveOverview.measured && saveOverview.totalBytes > 0}
    <span class="size">{storageSize(saveOverview.totalBytes)}</span>
  {/if}
  <button class="quiet" aria-label={t("管理存档")} onclick={() => nav.go({ name: "save-storage" })}>
    {t("打开")}
  </button>
</div>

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
    font-variant-numeric: tabular-nums;
  }
  .badge.warn {
    color: var(--danger);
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
