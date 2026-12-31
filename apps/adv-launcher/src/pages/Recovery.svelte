<script lang="ts">
  import ReportBackdrop from "../components/ReportBackdrop.svelte";
  import ReportRecovery from "../components/ReportRecovery.svelte";
  import { t } from "../lib/i18n.svelte";
  import type { LaunchProblem } from "../lib/launch-problem";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { textLang } from "../lib/text-lang";

  let { gameId, problem }: { gameId: string; problem: LaunchProblem } = $props();
  const game = $derived(library.get(gameId));
  const title = $derived(game?.title ?? t("已移除的游戏"));
</script>

<svelte:window onkeydown={(event) => {
  if (event.key === "Escape" && !event.isComposing && !event.defaultPrevented) nav.back();
}} />

<div class="screen">
  <ReportBackdrop coverUrl={game?.coverUrl} cover={game?.cover ?? "cv1 scene3"} dim />
  <main class="scroll">
    <section aria-labelledby="recovery-title">
      <h1 id="recovery-title" lang={textLang(title)}>{title}</h1>
      <ReportRecovery {gameId} {problem} />
    </section>
  </main>
</div>

<style>
  .screen { position: relative; height: 100%; }
  main {
    position: relative;
    display: flex;
    box-sizing: border-box;
    height: 100%;
    overflow: auto;
    padding: max(var(--safe-top), var(--section-padding)) max(var(--safe-right), var(--section-padding))
      max(var(--safe-bottom), var(--section-padding)) max(var(--safe-left), var(--section-padding));
  }
  section {
    width: min(100%, 480px);
    box-sizing: border-box;
    margin: auto;
    padding: var(--section-padding);
    background: var(--panel);
    color: var(--fg);
    box-shadow: var(--shadow);
    border-radius: var(--dialog-radius);
  }
  h1 { margin: 0 0 var(--section-gap); font-size: var(--text-heading); overflow-wrap: anywhere; }
</style>
