<script lang="ts">
  import { untrack } from "svelte";
  import { t } from "../lib/i18n.svelte";
  import type { WorkSearch } from "../lib/metadata-link.svelte";
  import { binding, bindings } from "../lib/play-sync.svelte";

  let { lookup, onswitch }: { lookup: WorkSearch; onswitch: () => void } = $props();
  const account = bindings.bangumi;
  const relevant = $derived(lookup.source === "bangumi" && lookup.searched);
  $effect(() => {
    if (relevant) untrack(() => void binding("bangumi", "account"));
  });
</script>

<!-- Bangumi leaves adult subjects out of anonymous results without saying so. -->
{#if relevant && !account.busy && !account.account && !account.error}
  <p>
    {t("未登录 Bangumi，部分作品可能不会显示。可在设置的「资料源与账号」中绑定。")}
    {#if lookup.byTitle}<button type="button" class="quiet" disabled={lookup.busy} onclick={onswitch}>{t("在 VNDB 中搜索")}</button>{/if}
  </p>
{/if}

<style>
  p {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0 var(--form-gap);
    margin: 0;
    font-size: var(--text-body);
    color: var(--fg3);
  }
  button {
    padding: 4px 0;
    color: var(--accent);
  }
</style>
