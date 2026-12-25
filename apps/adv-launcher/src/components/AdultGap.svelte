<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import type { MetadataSearch } from "../lib/metadata.svelte";

  let { lookup, onswitch }: { lookup: MetadataSearch; onswitch: () => void } = $props();
</script>

<!-- Bangumi leaves adult subjects out of anonymous results without saying so. -->
{#if lookup.source === "bangumi" && lookup.searched}
  <p>
    {t("Bangumi 的搜索结果不含成人作品。")}
    {#if lookup.byTitle}<button type="button" class="quiet" disabled={lookup.busy} onclick={onswitch}>{t("在 VNDB 中搜索")}</button>{/if}
  </p>
{/if}

<style>
  p {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0 12px;
    margin: 0;
    font-size: 13px;
    color: var(--fg3);
  }
  button {
    padding: 12px 0;
    color: var(--accent);
  }
</style>
