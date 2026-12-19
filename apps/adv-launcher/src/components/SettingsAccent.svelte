<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { ACCENTS, setPref } from "../lib/settings-form.svelte";

  let { touch = false }: { touch?: boolean } = $props();
</script>

<div class="swatches" class:touch role="group" aria-label={t("强调色")}>
  {#each ACCENTS as a (a.value)}
    <button
      data-accent={a.value}
      title={t(a.label)}
      aria-label={t(a.label)}
      aria-pressed={prefs.accent === a.value}
      onclick={() => setPref("accent", a.value)}
    >
      <span></span>
    </button>
  {/each}
</div>

<style>
  .swatches {
    display: grid;
    grid-template-columns: repeat(8, minmax(0, 1fr));
    width: min(100%, 336px);
  }
  button {
    all: unset;
    display: grid;
    justify-items: center;
    align-content: center;
    height: 40px;
    border-radius: 12px;
    cursor: pointer;
  }
  button span {
    width: 26px;
    height: 26px;
    border-radius: 50%;
    background: var(--swatch);
    box-shadow: inset 0 0 0 1px var(--line), 0 2px 5px var(--line);
  }
  button[aria-pressed="true"] span {
    outline: 2px solid var(--accent);
    outline-offset: 3px;
  }
  button:focus-visible { outline: 2px solid var(--accent); }
  .touch {
    width: 100%;
    grid-template-columns: repeat(4, minmax(0, 1fr));
    row-gap: 6px;
  }
  .touch button { height: 46px; }
  .touch button span { width: 34px; height: 34px; }
  :global([data-layout="floating"]) .swatches:not(.touch) { width: min(100%, 368px); }
  :global([data-layout="floating"]) .swatches:not(.touch) button span { width: 30px; height: 30px; }
  :global([data-layout="floating"]) .touch button { height: 50px; }
  :global([data-layout="floating"]) .touch button span { width: 38px; height: 38px; }
</style>
