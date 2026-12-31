<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { codepageLabel, lastPlayedLabel, playTimeLabel } from "../lib/format";
  import type { Codepage } from "../lib/host";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { SOURCES, workKey } from "../lib/metadata";
  import type { Game } from "../lib/types";
  import { GameLocale } from "../lib/windows-tools.svelte";
  import LocalePicker from "./LocalePicker.svelte";
  import DetailSaveRow from "./DetailSaveRow.svelte";
  import Icon from "./Icon.svelte";
  import VndbLink from "./VndbLink.svelte";

  let { game, phone = false }: { game: Game; phone?: boolean } = $props();
  const locale = new GameLocale(() => game);
  const source = $derived(SOURCES[workKey(game)?.source ?? "vndb"].name);
</script>

<dl class="meta" class:phone>
  <dt>{t("上次游玩")}</dt><dd>{lastPlayedLabel(game.lastPlayed, library.now)}</dd>
  <dt>{t("累计时长")}</dt><dd>{playTimeLabel(game.playMinutes)}</dd>
  {#if device.saveSets}<DetailSaveRow gameId={game.id} />{/if}
  <dt>{source}</dt><dd><VndbLink {game} /></dd>
  {#if device.windowsNative && !phone && locale.supported}
    <dt class="locale">Locale Emulator</dt>
    <dd><LocalePicker {locale} /></dd>
  {:else if !device.windowsNative}
    <dt>{t("编码")}</dt>
    <dd>
      <label class="cp" title={t("游戏文字的编码；乱码时换一种试试")}>
        <span>{codepageLabel(game.codepage)}</span>
        <Icon name="chevron-down" size={12} stroke={1.6} />
        <select
          aria-label={t("编码")}
          value={String(game.codepage)}
          onchange={(e) => void library.setRun(game.id, { codepage: Number(e.currentTarget.value) as Codepage })}
        >
          <option value="932">{t("日文")}</option>
          <option value="936">{t("简体中文")}</option>
          <option value="950">{t("繁体中文")}</option>
        </select>
      </label>
    </dd>
  {/if}
</dl>

<style>
  .meta {
    display: grid;
    grid-template-columns: auto minmax(0, 1fr);
    column-gap: 12px;
    row-gap: 12px;
    margin: 0;
    font-size: var(--text-body);
  }
  .meta dt {
    color: var(--fg3);
  }
  .meta dd {
    margin: 0;
    color: var(--fg);
    text-align: right;
    font-variant-numeric: tabular-nums;
  }
  .locale { align-self: center; }
  .cp {
    position: relative;
    display: inline-flex;
    align-items: center;
    gap: 4px;
    margin: -3px -6px -3px 0;
    padding: 3px 6px 3px 8px;
    border-radius: var(--radius-control);
    color: var(--fg);
    cursor: pointer;
  }
  .cp :global(svg) {
    color: var(--fg3);
  }
  .cp:hover {
    background: var(--hover);
  }
  .cp:has(select:focus-visible) {
    outline: 2px solid var(--accent);
  }
  .cp select {
    position: absolute;
    inset: 0;
    opacity: 0;
    cursor: pointer;
  }
  :global([data-layout="floating"]) .meta:not(.phone) { row-gap: 8px; }
  .meta.phone { column-gap: 20px; margin-top: 26px; font-size: var(--text-lead); }
  @media (max-height: 540px) and (min-width: 540px) {
    .meta.phone { margin-top: 16px; row-gap: 9px; font-size: var(--text-body); }
  }
</style>
