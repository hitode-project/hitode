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
    min-height: var(--row-height);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    border-bottom: 1px solid var(--line);
  }
  .t {
    font-size: var(--row-size);
    color: var(--fg);
    min-width: 0;
  }
  .quiet {
    flex: none;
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
