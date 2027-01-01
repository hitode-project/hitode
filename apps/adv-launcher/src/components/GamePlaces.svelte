<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
  import { device } from "../lib/device.svelte";
  import { permissionBlocked } from "../lib/android-access.svelte";
  import { t } from "../lib/i18n.svelte";
  import { canRevealGame, revealC, revealGame, revealLabel } from "../lib/reveal";
  import type { Game } from "../lib/types";

  /** Where a game keeps its files, as the last rows of its "Run" card. */
  let { game }: { game: Game } = $props();
  const label = $derived(canRevealGame() ? revealLabel() : "打开所在文件夹");
  const folder = $derived(game.path.split(/[\\/]/).filter(Boolean).at(-1) ?? "");
</script>

<div class="row">
  <span class="t">{t("游戏文件夹")}</span>
  <span class="folder" title={displayWinPath(game.path)}>{folder}</span>
  <button class="quiet" aria-label={t(label)} title={t(label)} disabled={game.offline !== null || permissionBlocked(game)} onclick={() => revealGame(game)}>{t("打开")}</button>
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
    min-height: var(--row-height);
    border-bottom: 1px solid var(--line);
    font-size: var(--row-size);
  }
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
