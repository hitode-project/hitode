<script lang="ts">
  import { MediaQuery } from "svelte/reactivity";
  import { ambientSurface, imagePalette } from "../lib/cover-hue";
  import { IMMERSIVE_STAGE_MEDIA, immersiveArtUrl } from "../lib/cover-light";
  import { readPalette } from "../lib/cover-palette";
  import { appearance } from "../lib/prefs.svelte";
  import { theme } from "../lib/theme.svelte";
  import type { Game } from "../lib/types";

  // The launch screen shows one game only, so its ground takes the colors of
  // the cover. Their lightness comes from the theme: text stays readable on
  // every cover, and none turns gray as a blurred picture does.
  let { game }: { game: Game } = $props();

  const immersiveStage = new MediaQuery(IMMERSIVE_STAGE_MEDIA);
  const artUrl = $derived(
    appearance.skin.layout === "immersive" ? immersiveArtUrl(game, immersiveStage.current) : game.coverUrl,
  );
  let palette = $state.raw<ReturnType<typeof imagePalette>>();
  $effect.pre(() => {
    const { id } = game;
    const coverUrl = artUrl;
    if (!coverUrl) {
      palette = undefined;
      return;
    }
    let live = true;
    const image = new Image();
    image.src = coverUrl;
    // The library has just shown this cover: usually its colors are there at once.
    const known = image.complete && image.naturalWidth ? imagePalette(image) : undefined;
    palette = known;
    if (!known) {
      image.decode().then(() => readPalette(image, id, () => live)).then((next) => { if (live) palette = next; }, () => {});
    }
    return () => { live = false; };
  });
</script>

<div class="ground" aria-hidden="true">
  {#if palette}
    <div class="tones" style:background={ambientSurface(palette.scheme(theme.dark), false)}></div>
  {:else if !artUrl}
    <div class="art {game.cover}"></div>
  {/if}
  <div class="veil"></div>
</div>

<style>
  .ground { position: absolute; inset: 0; overflow: clip; }
  .tones, .art, .veil { position: absolute; inset: 0; }
  /* The small picture of the colors fades at its very edge once stretched. */
  .tones { inset: -2%; }
  .art { inset: -20%; filter: blur(70px) saturate(1.2); opacity: 0.6; }
  /* The light spreads out from the cover as the screen opens. */
  .tones, .art { animation: bloom 0.6s var(--ease-glide) both; }
  @keyframes bloom {
    from { opacity: 0; transform: scale(1.35); }
  }
  /* A soft light behind the words. */
  .veil { background: radial-gradient(46% 42% at 50% 58%, color-mix(in srgb, var(--panel) 46%, transparent), transparent); }
  :global(:root[data-theme="dark"]) .veil { background: radial-gradient(46% 42% at 50% 58%, rgba(0, 0, 0, 0.2), transparent); }
  @media (prefers-reduced-motion: reduce) {
    .tones, .art { animation: none; }
  }
</style>
