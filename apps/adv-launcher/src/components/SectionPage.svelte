<script lang="ts">
  import type { Snippet } from "svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { appearance } from "../lib/prefs.svelte";
  import PhoneSettingsHeader from "./PhoneSettingsHeader.svelte";

  let { title, layout, toolbar, children }: {
    title: string;
    layout: "columns" | "summary";
    toolbar?: Snippet;
    children: Snippet;
  } = $props();
</script>

{#if device.phone}
  <PhoneSettingsHeader label={t("返回游戏库")} {title} />
{/if}
<main class="scroll" class:phone={device.phone} class:settings-groups={layout === "columns"} aria-label={title}>
  <div class="page {layout}" class:cards={appearance.cardPanels}>
    <div class="head">
      {#if !device.phone || !appearance.cardPanels}<h1>{title}</h1>{/if}
      {@render toolbar?.()}
    </div>
    {@render children()}
  </div>
</main>

<style>
  main { flex: 1 1 0; min-height: 0; overflow: auto; }
  .page {
    max-width: 600px;
    margin: 0 auto;
    padding: 64px 32px;
    box-sizing: border-box;
    display: flex;
    flex-direction: column;
    gap: 44px;
  }
  .summary { max-width: 720px; gap: 32px; }
  .cards { max-width: var(--overview-width); padding: 38px 28px; gap: 24px; }
  .head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 20px;
    flex-wrap: wrap;
  }
  h1 { margin: 0; font-size: 30px; line-height: 1.25; font-weight: 600; letter-spacing: -0.005em; }
  .cards h1 { font-size: 26px; }
  .cards.summary > :global(section) {
    padding: 26px;
    min-width: 0;
    background: var(--panel);
    border-radius: var(--panel-radius);
    box-shadow: var(--shadow);
  }
  .cards .head :global(.seg) { padding: 7px; background: var(--panel); box-shadow: var(--shadow); }
  .cards .head :global(.seg button.on::before) { background: var(--control-fill); }
  .head :global(.seg button) { min-width: 52px; }
  .columns > :global(.stack) { display: contents; }
  .cards.columns { container-type: inline-size; }
  @container (min-width: 800px) {
    .cards.columns > :global(.stack) {
      display: block;
      column-count: 2;
      column-gap: var(--section-gap);
      overflow-anchor: none;
    }
    .cards.columns > :global(.stack > .sec) {
      break-inside: avoid;
      margin-bottom: var(--section-gap);
    }
    .cards.columns > :global(.stack > .column-start) { break-before: column; }
  }
  @media (min-width: 960px) {
    .cards.summary { display: grid; grid-template-columns: minmax(252px, 30%) minmax(0, 1fr); align-items: start; }
    .cards.summary .head { grid-column: 1 / -1; }
    .cards.summary > :global(.overview) { grid-row: 2 / span 2; }
    .cards.summary > :global(section) { grid-column: 2; }
  }
  .phone { scrollbar-width: none; }
  .phone::-webkit-scrollbar { display: none; }
  .phone .page {
    --inset: 20px;
    padding: 8px calc(var(--safe-right) + var(--inset)) calc(var(--safe-bottom) + 14px) calc(var(--safe-left) + var(--inset));
    gap: 32px;
    max-width: none;
  }
  .phone .summary { gap: 24px; }
  .phone .cards { --inset: 16px; gap: var(--section-gap); }
  .phone .head { display: contents; }
  .phone .cards.summary > :global(section) { padding: var(--section-padding); }
  .phone .head :global(.seg) { display: flex; }
  .phone .head :global(.seg button) { min-width: 0; flex: 1; height: 40px; font-size: 15px; }
  .phone .cards .head :global(.seg) { align-self: center; padding: 5px; }
  .phone .cards .head :global(.seg button) { min-width: 50px; }
</style>
