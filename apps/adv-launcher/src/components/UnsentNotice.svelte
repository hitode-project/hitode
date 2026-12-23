<script lang="ts">
  import Notice from "./Notice.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { network } from "../lib/network.svelte";

  const game = $derived(network.unsent ? library.get(network.unsent) : undefined);
</script>

{#if game}
  <Notice onclose={() => (network.unsent = null)}>
    {t("「{0}」的存档未同步到服务器", game.title)}
    {#snippet actions()}
      <button class="action" onclick={() => nav.go({ name: "game-files", gameId: game.id })}>{t("查看")}</button>
    {/snippet}
  </Notice>
{/if}
