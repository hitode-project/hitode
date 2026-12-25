<script lang="ts">
  import { unfold } from "../lib/transitions";
  import Cover from "./Cover.svelte";
  import Icon from "./Icon.svelte";
  import RecordDialog from "./RecordDialog.svelte";
  import { lastPlayedLabel, playTimeLabel } from "../lib/format";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { textLang } from "../lib/text-lang";

  interface Props {
    thumb?: number;
  }

  let { thumb = 28 }: Props = $props();

  let selectedId = $state<string | null>(null);
  const selected = $derived(selectedId ? library.record(selectedId) ?? null : null);

  const records = $derived(
    [...library.records].sort(
      (a, b) => (b.lastPlayed ?? b.archivedAt ?? 0) - (a.lastPlayed ?? a.archivedAt ?? 0),
    ),
  );
</script>

{#if records.length}
  <section aria-labelledby="stats-archived">
    <h2 id="stats-archived">{t("已移出游戏库")}</h2>
    <ol>
      {#each records as rec (rec.id)}
        <li transition:unfold>
          <button
            type="button"
            class="row-btn"
            style:min-height="{thumb * 2}px"
            onclick={() => (selectedId = rec.id)}
          >
            <Cover game={rec} style="flex: 0 0 auto; width: {thumb}px; border-radius: 3px; box-shadow: 0 0 0 1px var(--line)" />
            <span class="body">
              <span class="head">
                <span class="title" lang={textLang(rec.title)}>{rec.title}</span>
                <span class="v">{playTimeLabel(rec.playMinutes)}</span>
              </span>
              {#if rec.lastPlayed !== null}
                <span class="sub">{lastPlayedLabel(rec.lastPlayed, library.now)}</span>
              {/if}
            </span>
            <span class="chev" aria-hidden="true"><Icon name="chevron-right" size={14} stroke={1.6} /></span>
          </button>
        </li>
      {/each}
    </ol>
  </section>
{/if}

{#if selected}
  <RecordDialog record={selected} onclose={() => (selectedId = null)} />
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
  .body {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 3px;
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
  .v {
    font-size: 13px;
    color: var(--fg2);
    white-space: nowrap;
    font-variant-numeric: tabular-nums;
  }
  .sub {
    font-size: 12px;
    color: var(--fg3);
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
  @media (prefers-reduced-motion: reduce) {
    .chev {
      transition: none;
    }
  }
</style>
