<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { revealFolder } from "../lib/fake-settings";
  import { t } from "../lib/i18n.svelte";
  import { canReveal, reveal, revealC, revealLabel } from "../lib/reveal";
  import type { Game } from "../lib/types";

  /** Where a game keeps its files, as the last rows of its "Run" card. */
  let { game }: { game: Game } = $props();
  const folder = $derived(game.path.split(/[\\/]/).filter(Boolean).at(-1) ?? "");
</script>

<div class="row">
  <span class="t">{t("游戏文件夹")}</span>
  <span class="folder" title={game.path}>{folder}</span>
  {#if canReveal()}
    <button class="quiet" aria-label={t(revealLabel())} title={t(revealLabel())} disabled={game.offline !== null} onclick={() => reveal(game.path)}>{t("打开")}</button>
  {:else}
    <button class="quiet" aria-label={t("打开所在文件夹")} onclick={() => revealFolder(game.path)}>{t("打开")}</button>
  {/if}
</div>
{#if device.gameView || device.simulated}
  <div class="row">
    <span class="t">{t("C 盘")}</span>
    <button class="quiet" aria-label={t("打开 C 盘")} onclick={revealC}>{t("打开")}</button>
  </div>
{/if}

<style>
  .row {
    display: flex;
    align-items: center;
    gap: 12px;
    min-height: 52px;
    border-bottom: 1px solid var(--line);
    font-size: 14px;
  }
  :global([data-device="phone"]) .row { min-height: 56px; font-size: 15px; }
  .t { flex: 1 0 auto; }
  .folder {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: 12px;
    color: var(--fg3);
  }
  .quiet { flex: none; }
</style>
