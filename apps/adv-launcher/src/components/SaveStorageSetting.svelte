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
    min-height: 56px;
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
    font-size: 14px;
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
