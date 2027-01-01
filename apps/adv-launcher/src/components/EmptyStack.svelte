<script lang="ts" module>
  let dealt = false;
</script>

<script lang="ts">
  import { onMount } from "svelte";
  import { appearance } from "../lib/prefs.svelte";

  const animate = !dealt && document.documentElement.dataset.motion === undefined;
  onMount(() => { dealt = true; });
</script>

<!-- Three covers to come. The card styles paint a little scene on each. -->
<div aria-hidden="true" class="stack" class:animate class:scenes={appearance.cardPanels}>
  <div class="ghost-card" style="--turn: -6deg; --drop: 6px; --fade: .6; --shift: -48">
    {#if appearance.cardPanels}
      <svg viewBox="0 0 50 70"><circle cx="25" cy="33" r="11" fill="#fff" opacity=".9" /><path d="M0 44q12-5 25 0t25 0v26H0z" fill="#fff" opacity=".35" /><path d="M0 54q12-5 25 0t25 0v16H0z" fill="#fff" opacity=".4" /></svg>
    {/if}
  </div>
  <div class="ghost-card" style="--turn: 0deg; --drop: 0px; --fade: 1; --shift: 0">
    {#if appearance.cardPanels}
      <svg viewBox="0 0 50 70"><path d="M25 21c1.6 9 4.6 12 13.5 13.500C29.6 36 26.6 39 25 48c-1.6-9-4.6-12-13.5-13.500C20.4 33 23.4 30 25 21z" fill="#fff" opacity=".95" /><circle cx="38" cy="19" r="2.2" fill="#fff" opacity=".8" /><circle cx="12" cy="52" r="1.7" fill="#fff" opacity=".7" /><circle cx="37" cy="54" r="1.2" fill="#fff" opacity=".7" /></svg>
    {/if}
  </div>
  <div class="ghost-card" style="--turn: 6deg; --drop: 6px; --fade: .6; --shift: 62">
    {#if appearance.cardPanels}
      <svg viewBox="0 0 50 70"><path d="M13 31a7 7 0 0 1 13-3 6 6 0 0 1 9 5 4.5 4.5 0 0 1-1 9H14a5.5 5.5 0 0 1-1-11z" fill="#fff" opacity=".92" /><path d="M0 70V58q14-10 27-3t23-4v19z" fill="#fff" opacity=".4" /></svg>
    {/if}
  </div>
</div>

<style>
  .stack {
    display: flex;
    align-items: flex-end;
    gap: 10px;
    margin-bottom: 32px;
  }
  .ghost-card {
    width: 64px;
    aspect-ratio: 5 / 7;
    border-radius: 7px;
    background: var(--field);
    border: 1px solid var(--line);
    transform: rotate(var(--turn)) translateY(var(--drop));
    opacity: var(--fade);
  }
  .ghost-card:nth-child(2) { width: 76px; }
  .scenes { gap: 0; }
  .scenes .ghost-card {
    --tone: calc(var(--hue) + var(--shift));
    box-sizing: border-box;
    width: 92px;
    margin-inline: -7px;
    border: 3px solid var(--panel);
    border-radius: 16px;
    overflow: hidden;
    opacity: 1;
    background: linear-gradient(165deg, oklch(.8 .13 var(--tone)), oklch(.87 .1 calc(var(--tone) + 45)));
    box-shadow: 0 14px 26px -10px oklch(.6 .14 var(--tone) / .55);
  }
  .scenes .ghost-card:nth-child(2) { width: 112px; z-index: 1; }
  :global([data-theme="dark"]) .scenes .ghost-card {
    background: linear-gradient(165deg, oklch(.6 .15 var(--tone)), oklch(.7 .13 calc(var(--tone) + 45)));
  }
  svg { display: block; width: 100%; height: 100%; }
  @media (prefers-reduced-motion: no-preference) {
    .scenes.animate .ghost-card { animation: deal var(--motion-page) var(--ease-glide) both; }
    .scenes.animate .ghost-card:nth-child(2) { animation-delay: 60ms; }
    .scenes.animate .ghost-card:nth-child(3) { animation-delay: 120ms; }
  }
  @keyframes deal { from { opacity: 0; transform: translateY(36px) rotate(0deg); } }
</style>
