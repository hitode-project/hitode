<script lang="ts">
  import { workLabel } from "../lib/metadata.svelte";
  import Vndb from "./Vndb.svelte";
  import { t } from "../lib/i18n.svelte";
  import type { Game } from "../lib/types";
  let { game }: { game: Game } = $props();
  let open = $state(false);
</script>
<button class="vndb-link" onclick={() => (open = true)}>
  {game.vndb ? workLabel(game.vndb.id) : t("未关联")} ›
</button>
{#if open}<Vndb {game} onclose={() => (open = false)} />{/if}

<style>
  .vndb-link {
    all: unset;
    display: inline-flex;
    align-items: center;
    margin: -3px -6px;
    padding: 3px 6px;
    border-radius: 6px;
    font-size: inherit;
    color: var(--fg2);
    cursor: pointer;
    white-space: nowrap;
  }
  .vndb-link:hover {
    background: var(--hover);
    color: var(--fg);
  }
  .vndb-link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
    border-radius: 4px;
  }
</style>
