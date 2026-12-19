<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { nav } from "../lib/nav.svelte";

  import { activeSkin } from "../lib/prefs.svelte";

  let { label = t("返回"), title = "", onback }: { label?: string; title?: string; onback?: () => void } = $props();
  const floating = $derived(activeSkin().layout === "floating");
</script>

<header class:floating>
  <button class="back page-back" aria-label={label} onclick={onback ?? (() => { if (!nav.requestBack()) nav.back(); })}>
    <svg width="22" height="22" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9.5 3.5L5 8l4.5 4.5"></path></svg>
  </button>
  {#if floating && title}<h1 class="page-title">{title}</h1>{/if}
</header>

<style>
  header {
    flex: 0 0 auto;
    padding: calc(var(--safe-top) + 6px) calc(var(--safe-right) + 8px) 0 calc(var(--safe-left) + 8px);
  }
  header.floating {
    display: flex;
    gap: 10px;
    align-items: center;
    padding: calc(var(--safe-top) + 10px) calc(var(--safe-right) + 16px) 14px calc(var(--safe-left) + 16px);
  }
  .floating .back { width: 48px; height: 48px; }
  .back {
    all: unset;
    box-sizing: border-box;
    width: 44px;
    height: 44px;
    display: grid;
    place-items: center;
    border-radius: 22px;
    color: var(--fg);
    cursor: pointer;
  }
  .back:active {
    background: var(--field);
  }
  .back:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
</style>
