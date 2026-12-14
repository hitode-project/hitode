<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";
  import { radialPageTitle, showRadialSettings } from "../lib/radial-settings";
</script>

<!-- The shared quick radial and pen shortcuts, outside any game. -->
{#if showRadialSettings()}
  <div class="row">
    <span class="t">{t(radialPageTitle())}</span>
    <button class="quiet" onclick={() => nav.go({ name: "radial" })}>{t("管理")}</button>
  </div>
{/if}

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
    font-size: 14px;
    color: var(--fg);
    min-width: 0;
  }
  .quiet {
    flex: none;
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
