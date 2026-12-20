<script module lang="ts">
  // Reuse the ratio measured by a sticker before a detail image loads.
  // A replacement URL invalidates it without retaining old image elements.
  const aspects = new WeakMap<object, { url: string; ratio: number }>();
</script>

<script lang="ts">
  import type { Snippet } from "svelte";
  import { fade } from "svelte/transition";
  import { coverHue } from "../lib/cover-hue";
  import { library } from "../lib/library.svelte";
  import { appearance, prefs } from "../lib/prefs.svelte";
  import type { Game } from "../lib/types";

  interface Props {
    game: Game;
    /** Extra content over the art (badges, reveal buttons). */
    children?: Snippet<[{ hidden: boolean }]>;
    style?: string;
    measure?: (url: string, ratio: number) => void;
    hero?: boolean;
    lazy?: boolean;
    onart?: ((image: HTMLImageElement | undefined) => void) | undefined;
    blend?: boolean;
    ontint?: ((hue: number | undefined) => void) | undefined;
  }

  let { game, children, style = "", measure, ontint, onart, hero = false, blend = false, lazy = false }: Props = $props();

  let loaded = $state<{ url: string; ratio: number; image: HTMLImageElement }>();
  // Hold the old dimensions until the incoming image has a natural size.
  const ratio = $derived.by(() => {
    if (loaded && loaded.url === game.coverUrl) return loaded.ratio;
    const known = aspects.get(game);
    if (known && known.url === game.coverUrl) return known.ratio;
    return blend && game.coverUrl && loaded ? loaded.ratio : 5 / 7;
  });

  /** Adult covers stay blurred until revealed in the detail panel. */
  const hidden = $derived(game.nsfw && prefs.blurAdult && !library.revealed[game.id]);

  const hue = $derived(loaded && loaded.url === game.coverUrl && !hidden &&
    (ontint || (measure && appearance.floatingLibrary)) ? coverHue(loaded.image, game) : undefined);
  $effect(() => ontint?.(hue));
  $effect(() => {
    if (!game.coverUrl || hidden) onart?.(undefined);
    else if (loaded?.url === game.coverUrl) onart?.(loaded.image);
  });
</script>

{#snippet photo(url: string)}
  <img
    loading={lazy ? "lazy" : "eager"} decoding="async" src={url} alt="" draggable="false"
    onload={(event) => {
      const img = event.currentTarget;
      if (!(img instanceof HTMLImageElement) || !img.naturalHeight || url !== game.coverUrl) return;
      const aspect = img.naturalWidth / img.naturalHeight;
      if (measure || hero) aspects.set(game, { url, ratio: aspect });
      if (hero || measure || ontint || onart) loaded = { url, ratio: aspect, image: img };
      measure?.(url, aspect);
    }}
    onerror={(event) => {
      if (event.currentTarget instanceof HTMLImageElement) event.currentTarget.hidden = true;
      if (url !== game.coverUrl) return;
      if (blend || onart) loaded = undefined;
      onart?.(undefined);
      measure?.(url, 0);
    }}
  />
{/snippet}

<div
  class="cv"
  class:hero
  class:tile={!!measure}
  style:--cover-hue={hue}
  style:--ratio={hero ? ratio : undefined}
  class:gone={prefs.dimOfflineCards && game.offline === "missing"}
  class:unplugged={prefs.dimOfflineCards && game.offline === "disk"}
  {style}
>
  <div
    class="art {game.cover}"
    class:placeholder={!game.coverUrl}
    class:blur={hidden}
  >
    {#if game.coverUrl}
      {@const url = game.coverUrl}
      {#if blend && !hidden}
        <!-- A new key even on A → B → A: resuming an outgoing image would
             skip its load event and leave B's dimensions on A. -->
        {@const frame = { url }}
        {#key frame}
          <div class="frame" out:fade={{ duration: 210 }}>
            {@render photo(frame.url)}
          </div>
        {/key}
      {:else}
        {#key url}{@render photo(url)}{/key}
      {/if}
    {/if}
  </div>
  {@render children?.({ hidden })}
</div>

<style>
  .cv {
    position: relative;
    aspect-ratio: 5 / 7;
    border-radius: 6px;
    overflow: hidden;
    box-shadow: 0 0 0 1px var(--line), 0 1px 2px rgba(0, 0, 0, 0.06);
    transition: transform 0.18s ease, box-shadow 0.18s ease;
  }
  .tile {
    height: var(--cover-height);
    aspect-ratio: auto;
    border-radius: var(--cover-radius);
    flex: none;
    box-shadow: var(--shadow, 0 0 0 1px var(--line), 0 3px 7px rgba(0, 0, 0, 0.1));
  }
  :global([data-layout="floating"]) .cv:is(.tile, .hero) {
    --art-shadow: oklch(.46 .12 var(--cover-hue, var(--hue)) / .38);
    box-shadow: 0 2px 4px var(--line), 0 16px 24px -12px var(--art-shadow);
  }
  :global([data-layout="floating"]) .cv.hero {
    border-radius: 24px;
    box-shadow: 0 0 0 5px var(--panel), 0 25px 42px -10px var(--art-shadow);
  }
  .hero {
    align-self: center;
    width: min(100%, calc(var(--hero-height, 320px) * var(--ratio)));
    aspect-ratio: var(--ratio);
    flex: none;
    border-radius: 14px;
    box-shadow: var(--shadow, 0 14px 30px rgba(0, 0, 0, .18));
  }
  img {
    position: relative;
    width: 100%;
    height: 100%;
    object-fit: cover;
    object-position: center;
    pointer-events: none;
  }
  .hero img { object-fit: contain; }
  .frame { position: absolute; inset: 0; pointer-events: none; }
  /* The outgoing frame fades over the new one. The box ends at the image's
     natural ratio, so only the intermediate frames need to crop. */
  .frame:not(:last-child) { z-index: 1; }
  .hero .frame img { object-fit: cover; }
  .art {
    position: absolute;
    inset: 0;
  }
  .art.placeholder::after {
    content: "";
    position: absolute;
    inset: 0;
    background: radial-gradient(38% 52% at 58% 100%, rgba(255, 255, 255, 0.26), rgba(255, 255, 255, 0) 70%),
      linear-gradient(180deg, rgba(0, 0, 0, 0) 62%, rgba(0, 0, 0, 0.14));
  }
  .art.blur {
    filter: blur(16px) saturate(0.8);
    transform: scale(1.25);
  }
  .gone .art {
    filter: grayscale(1);
    opacity: 0.42;
  }
  .gone .art.blur {
    filter: blur(16px) grayscale(1);
  }
  .unplugged .art {
    opacity: 0.72;
  }
  @media (prefers-reduced-motion: reduce) {
    .cv { transition: none; }
  }
</style>
