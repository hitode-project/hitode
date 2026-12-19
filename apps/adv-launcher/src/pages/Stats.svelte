<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import ArchivedRecords from "../components/ArchivedRecords.svelte";
  import SettingsSeg from "../components/SettingsSeg.svelte";
  import StatsChart from "../components/StatsChart.svelte";
  import { activeSkin } from "../lib/prefs.svelte";
  import StatsHero from "../components/StatsHero.svelte";
  import StatsRank from "../components/StatsRank.svelte";
  import { library } from "../lib/library.svelte";
  import { inTauri } from "../lib/bridge";
  import { STATS_RANGES, defaultBucket, fakeOlderDays, historyOlderDays, playLogs, rangeStats, type StatsRange } from "../lib/stats";

  let range = $state<StatsRange>("month");
  let pick = $state<number | null>(null);
  const data = $derived(rangeStats(playLogs(library.allForStats, library.now, inTauri ? historyOlderDays : fakeOlderDays), range, new Date(library.now)));
  const selected = $derived(pick ?? defaultBucket(data.buckets));
  const floating = $derived(activeSkin().layout === "floating");
</script>

<main class="scroll" style="flex: 1 1 0; min-height: 0; overflow: auto">
  <div class="page" class:floating>
    <div class="head">
      <h1>{t("游玩统计")}</h1>
      <SettingsSeg
        label={t("时间范围")}
        value={range}
        onpick={(v) => {
          range = v;
          pick = null;
        }}
        options={STATS_RANGES}
      />
    </div>

    <StatsHero {data} />

    <StatsChart
      title={data.chartTitle}
      buckets={data.buckets}
      scale={data.scale}
      labelEvery={data.labelEvery}
      {selected}
      onselect={(i) => (pick = i)}
      height={floating ? 136 : 220}
    />

    <StatsRank rows={data.rank} thumb={30} />

    <ArchivedRecords thumb={30} />
  </div>
</main>

<style>
  .page {
    max-width: 720px;
    margin: 0 auto;
    padding: 64px 32px;
    box-sizing: border-box;
    display: flex;
    flex-direction: column;
    gap: 32px;
  }
  .floating {
    max-width: 1152px;
    padding: 38px 28px;
    gap: 24px;
  }
  .floating > :global(section) {
    padding: 26px;
    min-width: 0;
    background-color: var(--panel);
    border-radius: var(--panel-radius);
    box-shadow: var(--shadow);
  }
  @media (min-width: 960px) {
    .floating {
      display: grid;
      grid-template-columns: minmax(252px, 30%) minmax(0, 1fr);
      align-items: start;
    }
    .floating .head { grid-column: 1 / -1; }
    .floating > :global(.overview) { grid-row: 2 / span 2; }
    .floating > :global(section) { grid-column: 2; }
  }
  .floating .head :global(.seg) { padding: 7px; background: var(--panel); box-shadow: var(--shadow); }
  .floating .head :global(.seg button.on) { background: var(--control-fill); }
  .floating h1 { font-size: 26px; }
  .head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 20px;
    flex-wrap: wrap;
  }
  h1 {
    margin: 0;
    font-size: 30px;
    line-height: 1.25;
    font-weight: 600;
    letter-spacing: -0.005em;
  }
  .head :global(.seg button) {
    min-width: 52px;
  }
</style>
