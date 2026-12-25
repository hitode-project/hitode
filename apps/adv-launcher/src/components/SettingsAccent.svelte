<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { prefs, type Accent } from "../lib/prefs.svelte";
  import { ACCENTS, setPref } from "../lib/settings-form.svelte";

  let { touch = false, preview }: {
    touch?: boolean;
    preview?: (accent: Accent) => string | undefined;
  } = $props();
</script>

<div class="swatches" class:touch={touch && !preview} class:scenes={!!preview} role="group" aria-label={t("强调色")}>
  {#each ACCENTS as a (a.value)}
    <button
      data-accent={a.value}
      title={t(a.label)}
      aria-label={t(a.label)}
      aria-pressed={prefs.accent === a.value}
      onclick={() => setPref("accent", a.value)}
    >
      <span style:background-image={preview?.(a.value)}></span>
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
  :global([data-panels="cards"]) .swatches:not(.touch) { width: min(100%, 368px); }
  :global([data-panels="cards"]) .swatches:not(.touch) button span { width: 30px; height: 30px; }
  :global([data-panels="cards"]) .touch button { height: 50px; }
  :global([data-panels="cards"]) .touch button span { width: 38px; height: 38px; }
  :global(:root) .swatches.scenes {
    grid-template-columns: repeat(4, minmax(0, 1fr));
    gap: clamp(9px, 1.2vw, 14px);
    width: 100%;
  }
  :global(:root) .swatches.scenes button {
    height: clamp(44px, min(16vw, 15vh), 72px);
    justify-items: stretch;
    align-content: stretch;
  }
  :global(:root) .swatches.scenes button span {
    box-sizing: border-box;
    width: 100%;
    height: 100%;
    border: 3px solid var(--surface);
    border-radius: 14px;
    background-size: cover;
    background-position: center;
    position: relative;
    box-shadow: 0 1px 3px #15253a26, 0 5px 12px #15253a18;
  }
  .scenes button span::after {
    content: "";
    position: absolute;
    right: 5px;
    bottom: 5px;
    width: 12px;
    height: 12px;
    border-radius: 50%;
    background: var(--swatch);
    box-shadow: 0 0 0 2px var(--surface);
  }
  .scenes button[aria-pressed=true] span { outline: 3px solid var(--swatch); outline-offset: 0; }
  @media (prefers-reduced-motion:no-preference) {
    .scenes span {transition: transform var(--motion-slow) var(--ease-pop);}
    @media (hover:hover) {
      .scenes button:hover span {transform: translateY(-2px);}
    }
    .scenes button:active span {transform: scale(.95);}
  }
</style>
