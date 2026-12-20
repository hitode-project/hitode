<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import ArchivedRecords from "../components/ArchivedRecords.svelte";
  import SectionPage from "../components/SectionPage.svelte";
  import { device } from "../lib/device.svelte";
  import SettingsSeg from "../components/SettingsSeg.svelte";
  import StatsChart from "../components/StatsChart.svelte";
  import { appearance } from "../lib/prefs.svelte";
  import StatsHero from "../components/StatsHero.svelte";
  import StatsRank from "../components/StatsRank.svelte";
  import { library } from "../lib/library.svelte";
  import { inTauri } from "../lib/bridge";
  import { STATS_RANGES, defaultBucket, fakeOlderDays, historyOlderDays, playLogs, rangeStats, type StatsRange } from "../lib/stats";

  let range = $state<StatsRange>("month");
  let pick = $state<number | null>(null);
  const logs = $derived(playLogs(library.allForStats, library.now, inTauri ? historyOlderDays : fakeOlderDays));
  const data = $derived(rangeStats(logs, range, new Date(library.now)));
  const selected = $derived(pick ?? defaultBucket(data.buckets));
  const thumb = $derived(device.phone ? 28 : 30);
</script>

<SectionPage layout="summary" title={t("游玩统计")}>
  {#snippet toolbar()}
    <SettingsSeg
      label={t("时间范围")}
      variant={device.phone ? "phone" : "page"}
      value={range}
      onpick={(v) => {
        range = v;
        pick = null;
      }}
      options={STATS_RANGES}
    />
  {/snippet}
  <StatsHero {data} />
  <StatsChart
    title={data.chartTitle}
    buckets={data.buckets}
    scale={data.scale}
    labelEvery={data.labelEvery}
    {selected}
    onselect={(i) => (pick = i)}
    height={device.phone ? 160 : appearance.cardPanels ? 136 : 220}
  />
  <StatsRank rows={data.rank} {thumb} />
  <ArchivedRecords {thumb} />
</SectionPage>
