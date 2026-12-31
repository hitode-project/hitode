<script lang="ts">
  import { displayWinPath } from "../lib/display-path";
  import { device } from "../lib/device.svelte";
  import { permissionBlocked } from "../lib/android-access.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { canRevealGame, revealGame, revealLabel } from "../lib/reveal";
  import { trendBars } from "../lib/stats";
  import type { Game } from "../lib/types";
  import Icon from "./Icon.svelte";

  let { game, phone = false }: { game: Game; phone?: boolean } = $props();
  const iconSize = $derived(phone ? 15 : 14);
</script>

<div class="quick-links" class:phone>
  <button class="quick-link" class:span-all={!device.canLaunch} onclick={() => { library.focus = game.id; nav.go({ name: "game-files", gameId: game.id }); }}>
    <Icon name="folder" size={iconSize} />
    <span>{t("游戏文件")}</span>
  </button>
  {#if device.canLaunch}
    <button class="quick-link" onclick={() => { library.focus = game.id; nav.go({ name: "game-run", gameId: game.id }); }}>
      <svg width={iconSize} height={iconSize} viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" aria-hidden="true"><path d="M4.5 3.2L12.5 8l-8 4.8z"></path></svg>
      <span>{t("运行其他文件")}</span>
    </button>
  {/if}
  {#if !phone && canRevealGame()}
    <button class="quick-link span-all" title={displayWinPath(game.path)} disabled={game.offline !== null || permissionBlocked(game)} onclick={() => revealGame(game)}>
      <Icon name="folder" size={iconSize} />
      <span>{t(revealLabel())}</span>
    </button>
  {/if}
</div>
{#if game.lastPlayed !== null}
  <div class="activity" class:phone>
    <div class="trend-head"><span>{t("近 30 天")}</span><span>{game.sessions30} {t("次")}</span></div>
    <div class="trend" role="img" aria-label={t("近 30 天每日游玩时长")}>
      {#each trendBars(game.daily, phone ? 38 : 34) as day, i (i)}
        <span class="tb" class:on={day.on} style="height: {day.h}px"></span>
      {/each}
    </div>
  </div>
{/if}

<style>
  .quick-links {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 8px;
    margin-top: 16px;
  }
  .quick-link {
    all: unset;
    box-sizing: border-box;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    height: 34px;
    padding: 0 10px;
    border-radius: 99px;
    background: var(--field);
    color: var(--fg2);
    font-size: 12.5px;
    text-align: center;
    line-height: 1.1;
    cursor: pointer;
  }
  .quick-link:is(:hover, :active):not(:disabled) {
    background: var(--sel);
    color: var(--fg);
  }
  .quick-link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }
  .quick-link:disabled {
    opacity: 0.4;
    cursor: default;
  }
  .quick-link.span-all {
    grid-column: 1 / -1;
  }
  .activity { margin-top: 24px; }
  :global([data-layout="floating"]) .activity:not(.phone) { margin-top: 16px; }
  .trend-head {
    display: flex;
    justify-content: space-between;
    font-size: 12px;
    color: var(--fg3);
    margin-bottom: 8px;
  }
  .trend {
    display: flex;
    align-items: flex-end;
    gap: 2px;
    height: 36px;
    border-bottom: 1px solid var(--line);
  }
  .tb {
    flex: 1;
    min-width: 0;
    border-radius: 2px 2px 0 0;
    background: var(--line);
  }
  .tb.on {
    background: var(--chart);
  }
  :global([data-layout="floating"]) .quick-links:not(.phone) { margin-top: 0; }
  .quick-links.phone { margin-top: 18px; }
  .phone .quick-link { height: 40px; padding-inline: 12px; border-radius: 12px; font-size: 13.5px; }
  .activity.phone { margin-top: 22px; }
  .phone .trend { height: 40px; }
  @media (max-height: 540px) and (min-width: 540px) {
    .quick-links.phone { margin-top: 14px; }
    .phone .quick-link { height: 36px; font-size: 13px; }
    .activity.phone { margin-top: 16px; }
  }
</style>
