<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import Cover from "./Cover.svelte";
  import Icon from "./Icon.svelte";
  import RecordDialog from "./RecordDialog.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import type { StatsRankRow } from "../lib/stats";
  import type { Game } from "../lib/types";

  // "按作品": play time per game in the selected range.
  interface Props {
    rows: StatsRankRow[];
    /** Cover thumbnail width in px. */
    thumb?: number;
  }

  let { rows, thumb = 28 }: Props = $props();

  let selectedRecordId = $state<string | null>(null);
  const selectedRecord = $derived(selectedRecordId ? library.record(selectedRecordId) ?? null : null);

  function openGame(game: Game) {
    if (game.archived || !library.get(game.id)) {
      selectedRecordId = game.id;
      return;
    }
    library.focus = game.id;
    nav.home("all");
  }
</script>

<section aria-labelledby="stats-rank">
  <h2 id="stats-rank">{t("按作品")}</h2>
  {#if rows.length}
    <ol>
      {#each rows as r (r.game?.id ?? "other")}
        <li>
          {#if r.game}
            {@const game = r.game}
            <button
              type="button"
              class="row-item row-btn"
              style:min-height="{thumb * 2}px"
              onclick={() => openGame(game)}
            >
              <Cover {game} style="flex: 0 0 auto; width: {thumb}px; border-radius: 3px; box-shadow: 0 0 0 1px var(--line)" />
              <span class="body">
                <span class="head">
                  <span class="title" lang="ja">{r.title}</span>
                  {#if game.archived}
                    <span class="tag">{t("已移出库")}</span>
                  {/if}
                  <span class="v">{r.hours.toFixed(1)} {t("小时")}</span>
                </span>
                <span class="track" aria-hidden="true"><span style:width="{r.width}%"></span></span>
              </span>
              <span class="chev" aria-hidden="true"><Icon name="chevron-right" size={14} stroke={1.6} /></span>
            </button>
          {:else}
            <div class="row-item" style:min-height="{thumb * 2}px">
              <span class="cvx" style:width="{thumb}px" aria-hidden="true"></span>
              <span class="body">
                <span class="head">
                  <span class="title other" lang="zh-CN">{r.title}</span>
                  <span class="v">{r.hours.toFixed(1)} {t("小时")}</span>
                </span>
                <span class="track" aria-hidden="true"><span class="other" style:width="{r.width}%"></span></span>
              </span>
            </div>
          {/if}
        </li>
      {/each}
    </ol>
  {:else}
    <p>{t("这段时间没有游玩记录")}</p>
  {/if}
</section>

{#if selectedRecord}
  <RecordDialog record={selectedRecord} onclose={() => (selectedRecordId = null)} />
{/if}

<style>
  h2 {
    margin: 0 0 6px;
    font-size: 14px;
    font-weight: 500;
  }
  ol {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .row-item {
    display: flex;
    align-items: center;
    gap: 12px;
    width: calc(100% + 20px);
    margin: 0 -10px;
    padding: 6px 10px;
    box-sizing: border-box;
    border-radius: 10px;
  }
  .row-btn {
    all: unset;
    display: flex;
    align-items: center;
    gap: 12px;
    width: calc(100% + 20px);
    margin: 0 -10px;
    padding: 6px 10px;
    box-sizing: border-box;
    border-radius: 10px;
    cursor: pointer;
    text-align: left;
  }
  .row-btn:hover {
    background: var(--hover);
  }
  .row-btn:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }
  .chev {
    flex: 0 0 auto;
    display: grid;
    color: var(--fg3);
    opacity: 0.45;
    transition: opacity 0.14s ease, transform 0.14s ease;
  }
  .row-btn:hover .chev {
    opacity: 0.9;
    transform: translateX(2px);
  }
  .cvx {
    flex: 0 0 auto;
    aspect-ratio: 5 / 7;
    border-radius: 3px;
    background: var(--field);
    box-shadow: 0 0 0 1px var(--line);
  }
  .body {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 7px;
  }
  .head {
    display: flex;
    align-items: baseline;
    gap: 10px;
  }
  .title {
    flex: 1;
    min-width: 0;
    font-size: 14px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .title.other {
    color: var(--fg3);
  }
  .tag {
    flex: 0 0 auto;
    padding: 1px 6px;
    border-radius: 5px;
    background: var(--field);
    color: var(--fg3);
    font-size: 11px;
    line-height: 1.4;
    white-space: nowrap;
  }
  .v {
    font-size: 13px;
    color: var(--fg2);
    white-space: nowrap;
    font-variant-numeric: tabular-nums;
  }
  .track {
    height: 4px;
    border-radius: 2px;
    background: var(--field);
    overflow: hidden;
  }
  .track span {
    display: block;
    height: 100%;
    border-radius: 2px;
    background: var(--chart);
  }
  .track span.other {
    background: var(--fg3);
  }
  p {
    margin: 8px 0 0;
    font-size: 13px;
    color: var(--fg3);
  }
  @media (prefers-reduced-motion: reduce) {
    .chev {
      transition: none;
    }
  }
</style>
