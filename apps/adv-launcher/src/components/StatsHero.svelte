<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import Cover from "./Cover.svelte";
  import { appearance, prefs } from "../lib/prefs.svelte";
  import { setPref } from "../lib/settings-form.svelte";
  import type { RangeStats } from "../lib/stats";
  import { textLang } from "../lib/text-lang";

  // The range's total play time, its comparison, and a note while tracking is off.
  let { data }: { data: RangeStats } = $props();
  const floating = $derived(appearance.cardPanels);
  const top = $derived(data.rank[0]);
  let tint = $state<number>();
</script>

<div class="overview theme-panel" class:cover-wash={floating} style:--cover-hue={top?.game ? tint : undefined}>
  <div class="summary">
    <section class="hero">
      <span class="label">{data.heroLabel}</span>
      <span class="total">{data.totalHours.toFixed(1)}<span class="unit">{t("小时")}</span></span>
      <span class="delta">{data.delta}</span>
    </section>

    {#if !prefs.trackPlayTime}
      <div class="notice">
        <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="8" cy="8" r="6"></circle><path d="M8 7.2v4M8 4.9h.01"></path></svg>
        <span style="flex: 1">{t("记录游玩时间已关闭，之后的游玩不会计入统计。")}</span>
        <button class="link" onclick={() => setPref("trackPlayTime", true)}>{t("开启")}</button>
      </div>
    {/if}
  </div>
  {#if floating && top?.game}
    <div class="leader">
      <h2>{t("游玩最多")}</h2>
      <Cover game={top.game} hero upscale ontint={(hue) => { tint = hue; }} />
      <strong lang={textLang(top.title)}>{top.title}</strong>
      <span>{top.hours.toFixed(1)} {t("小时")}</span>
    </div>
  {/if}
</div>

<style>
  .overview, .summary { display: contents; }
  .overview.theme-panel.cover-wash {
    display: flex;
    flex-direction: column;
    min-width: 0;
    padding: 30px;
    gap: 24px;
  }
  .cover-wash .summary { display: grid; gap: 12px; }
  .cover-wash .hero { gap: 12px; }
  .cover-wash .total { font-size: clamp(40px, 4.7vw, 60px); overflow-wrap: anywhere; }
  .leader {
    --hero-height: 270px;
    display: flex;
    flex-direction: column;
    gap: 10px;
    margin-top: 26px;
    overflow-wrap: anywhere;
  }
  .leader h2 { font-size: 13px; color: var(--accent); margin: 0 0 8px; }
  .leader strong { margin-top: 14px; font-size: 18px; }
  .leader span { color: var(--fg2); font-size: 13px; }
  @media (max-width: 959px) {
    .overview.theme-panel.cover-wash {
      padding: 20px;
      position: relative;
      gap: 16px;
    }
    .overview.theme-panel.cover-wash:has(.leader) { padding-right: 40%; min-height: 142px; justify-content: center; }
    .cover-wash .hero { gap: 4px; }
    .cover-wash .total { font-size: clamp(26px, 10vw, 46px); }
    .cover-wash .unit { font-size: 13px; margin-left: 4px; }
    .leader { gap: 4px; margin-top: 0; }
    .leader :global(.cv.hero) {
      --hero-height: 146px;
      position: absolute;
      top: 50%;
      right: 7%;
      transform: translateY(-50%);
      max-width: 30%;
      border-radius: 16px;
    }
    .leader span { display: none; }
    .leader h2 { margin: 0; font-size: 12px; }
    .leader strong { margin: 0; font-size: 14px; }
  }
  .hero {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .label {
    font-size: 13px;
    color: var(--fg3);
  }
  .total {
    font-size: 56px;
    line-height: 1.1;
    font-weight: 600;
    letter-spacing: -0.01em;
  }
  .unit {
    font-size: 18px;
    font-weight: 500;
    color: var(--fg2);
    margin-left: 6px;
    letter-spacing: 0;
  }
  .delta {
    font-size: 13px;
    color: var(--fg2);
  }
  .link {
    flex: 0 0 auto;
  }
  .link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
</style>
