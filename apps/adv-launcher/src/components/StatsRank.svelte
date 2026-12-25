<script lang="ts">
  import { tick } from "svelte";
  import { t } from "../lib/i18n.svelte";
  import Cover from "./Cover.svelte";
  import Icon from "./Icon.svelte";
  import RecordDialog from "./RecordDialog.svelte";
  import { appearance } from "../lib/prefs.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import type { RankedGame, StatsRankRow } from "../lib/stats";
  import type { Game } from "../lib/types";
  import { textLang } from "../lib/text-lang";

  // "按作品": play time per game in the selected range.
  interface Props {
    rows: StatsRankRow[];
    /** Cover thumbnail width in px. */
    thumb?: number;
  }

  let { rows, thumb = 28 }: Props = $props();

  let tints = $state<Record<string, number | undefined>>({});
  const floating = $derived(appearance.cardPanels);
  let expanded = $state(false);
  let selectedRecordId = $state<string | null>(null);
  const selectedRecord = $derived(selectedRecordId ? library.record(selectedRecordId) ?? null : null);

  async function toggleOthers(button: HTMLButtonElement) {
    expanded = !expanded;
    if (!expanded) return;
    await tick();
    // The summary can sit at the very bottom of the scrollport.
    button.parentElement?.scrollIntoView({
      block: "nearest",
      behavior: matchMedia("(prefers-reduced-motion: reduce)").matches ? "instant" : "smooth",
    });
  }

  function openGame(game: Game) {
    if (game.archived || !library.get(game.id)) {
      selectedRecordId = game.id;
      return;
    }
    library.focus = game.id;
    nav.home("all");
  }
</script>

{#snippet gameRow(r: RankedGame)}
  {@const game = r.game}
  <button
    type="button"
    class="row-btn"
    style:min-height="{thumb * 2}px"
    onclick={() => openGame(game)}
  >
    <Cover {game}
      ontint={floating ? (hue) => { tints[game.id] = hue; } : undefined}
      style="flex: none; width: {thumb}px; border-radius: {floating ? 8 : 3}px; box-shadow: 0 0 0 1px var(--line)" />
    <span class="body">
      <span class="head">
        <span class="title" lang={textLang(r.title)}>{r.title}</span>
        {#if game.archived}
          <span class="tag">{t("已移出库")}</span>
        {/if}
        <span class="v">{r.hours.toFixed(1)} {t("小时")}</span>
      </span>
      <span class="track" style:--cover-hue={tints[game.id]} aria-hidden="true"><span style:width="{r.width}%"></span></span>
    </span>
    <span class="chev" aria-hidden="true"><Icon name="chevron-right" size={14} stroke={1.6} /></span>
  </button>
{/snippet}

<section aria-labelledby="stats-rank">
  <h2 id="stats-rank">{t("按作品")}</h2>
  {#if rows.length}
    <ol>
      {#each rows as r (r.game?.id ?? null)}
        <li>
          {#if r.game}
            {@render gameRow(r)}
          {:else}
            <button
              type="button"
              class="row-btn"
              style:min-height="{thumb * 2}px"
              aria-expanded={expanded}
              aria-controls="stats-other-games"
              onclick={(event) => toggleOthers(event.currentTarget)}
            >
              <span class="cvx" style:width="{thumb}px" aria-hidden="true">
                <Icon name="chevron-down" size={16} stroke={1.6} />
              </span>
              <span class="body">
                <span class="head">
                  <span class="title">{r.title}</span>
                  <span class="v">{r.hours.toFixed(1)} {t("小时")}</span>
                </span>
                <span class="track" aria-hidden="true"><span class="other" style:width="{r.width}%"></span></span>
              </span>
            </button>
            <ol id="stats-other-games" hidden={!expanded}>
              {#if expanded}
                {#each r.games as entry (entry.game.id)}
                  <li>{@render gameRow(entry)}</li>
                {/each}
              {/if}
            </ol>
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
  ol:not([hidden]) {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  li { scroll-margin-block: 16px; }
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
  /* Align the summary with rows that reserve space for a trailing chevron. */
  :global([data-panels="plain"]) .row-btn[aria-expanded] {
    padding-right: calc(10px + 12px + 14px);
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
    transition: opacity var(--motion-fast) ease, transform var(--motion-fast) ease;
  }
  .row-btn:hover .chev {
    opacity: 0.9;
    transform: translateX(2px);
  }
  .cvx {
    flex: none;
    display: grid;
    place-items: center;
    aspect-ratio: 1;
    border-radius: 50%;
    color: var(--fg2);
    background: var(--field);
    transition: transform var(--motion-base) ease;
  }
  [aria-expanded="true"] .cvx {
    color: var(--accent);
    transform: rotate(180deg);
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
  :global([data-panels="cards"]) .track { height: 8px; border-radius: 99px; }
  :global([data-panels="cards"]) .track span { border-radius: 99px; }
  :global([data-panels="cards"]) .chev { display: none; }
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
  :global([data-panels="cards"]) .track span:not(.other) {
    background: oklch(.8 .09 var(--cover-hue, var(--hue)));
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
    .chev, .cvx {
      transition: none;
    }
  }
</style>
