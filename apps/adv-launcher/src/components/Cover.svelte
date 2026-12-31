<script module lang="ts">
  import { deferCoverExit } from "../lib/grid-zoom";
  // Reuse the ratio measured by a sticker before a detail image loads.
  // A replacement URL invalidates it without retaining old image elements.
  const aspects = new WeakMap<object, { url: string; ratio: number }>();

  // Spread grid-tile hue sampling across frames so an initial burst of cover
  // loads never blocks painting with dozens of synchronous canvas readbacks.
  const hueQueue = new Set<() => void>();
  let hueFrame = 0;

  function drainHues() {
    const deadline = performance.now() + 4;
    for (const task of hueQueue) {
      if (performance.now() >= deadline) break;
      hueQueue.delete(task);
      task();
    }
    hueFrame = hueQueue.size ? requestAnimationFrame(drainHues) : 0;
  }

  function scheduleHue(task: () => void) {
    hueQueue.add(task);
    if (!hueFrame) hueFrame = requestAnimationFrame(drainHues);
    return () => {
      if (hueQueue.delete(task) && !hueQueue.size) {
        cancelAnimationFrame(hueFrame);
        hueFrame = 0;
      }
    };
  }

  // Share one observer across windowed covers so far-offscreen tiles release
  // decoded RGBA bitmaps while keeping a generous scroll buffer pre-mounted.
  type WindowPool = {
    observer: IntersectionObserver;
    callbacks: WeakMap<Element, (visible: boolean) => void>;
  };
  const phoneWindows = new WeakMap<Node, WindowPool>();
  const wideWindows = new WeakMap<Node, WindowPool>();
  function observeWindow(node: Element, scroller: HTMLElement | undefined, onChange: (visible: boolean) => void): () => void {
    if (typeof IntersectionObserver === "undefined") {
      onChange(true);
      return () => {};
    }
    // A viewport margin cannot see through the library's overflow clip.
    // Buffer adjacent rows inside the scrollport before a pinch reveals them.
    const phone = document.documentElement.dataset.device === "phone";
    const root = scroller ?? document;
    const windowObservers = phone ? phoneWindows : wideWindows;
    let pool = windowObservers.get(root);
    if (!pool) {
      const margin = scroller ? (phone ? "540px 0px" : "800px 0px") : (phone ? "900px 600px" : "2400px 800px");
      const callbacks = new WeakMap<Element, (visible: boolean) => void>();
      const observer = new IntersectionObserver(
        (entries) => {
          for (const entry of entries) {
            callbacks.get(entry.target)?.(entry.isIntersecting);
          }
        },
        { root: scroller ?? null, rootMargin: margin },
      );
      pool = { observer, callbacks };
      windowObservers.set(root, pool);
    }
    const { observer, callbacks } = pool;
    const recheck = () => {
      observer.unobserve(node);
      observer.observe(node);
    };
    let pending: Set<() => void> | undefined;
    callbacks.set(node, (visible) => {
      if (!visible && scroller) {
        pending = deferCoverExit(scroller, recheck);
        if (pending) return;
      }
      pending?.delete(recheck);
      onChange(visible);
    });
    observer.observe(node);
    return () => {
      pending?.delete(recheck);
      observer.unobserve(node);
      callbacks.delete(node);
    };
  }
</script>

<script lang="ts">
  import type { Snippet } from "svelte";
  import { MOTION } from "../lib/motion";
  import { reduced } from "../lib/reduced-motion";
  import { untrack } from "svelte";
  import { fade } from "svelte/transition";
  import { coverHue, peekCoverHue } from "../lib/cover-hue";
  import { placeholderHue } from "../lib/placeholder-cover";
  import {
    coverUpscaleMode,
    knownCoverDimensions,
    rememberCoverDimensions,
    requestCoverUpscale,
    resolvedCoverUrl,
  } from "../lib/cover-upscale.svelte";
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
    /** Prefer the game's Immersive artwork (`immersiveUrl`) when available. */
    immersive?: boolean;
    /** Allow on-demand 2x super-resolution when the cover is shown large. */
    upscale?: boolean;
    lazy?: boolean;
    /** Unmount far-offscreen `<img>` elements to release decoded cover bitmaps. */
    windowed?: boolean;
    scroller?: HTMLElement | undefined;
    onart?: ((image: HTMLImageElement | undefined) => void) | undefined;
    blend?: boolean;
    ontint?: ((hue: number | undefined) => void) | undefined;
  }

  let {
    game, children, style = "", measure, ontint, onart,
    hero = false, immersive = false, upscale = false, blend = false, lazy = false, windowed = false, scroller,
  }: Props = $props();

  let host = $state<HTMLElement>();
  let inWindow = $state(untrack(() => !windowed || !lazy));
  $effect(() => {
    if (!windowed || !host) {
      inWindow = true;
      return;
    }
    return observeWindow(host, scroller, (visible) => {
      inWindow = visible;
    });
  });

  const baseUrl = $derived(
    immersive ? (game.immersiveUrl ?? game.coverUrl) : (game.coverUrl ?? game.immersiveUrl),
  );

  // Retain only lightweight metadata unless the caller needs the live image element.
  let loaded = $state.raw<{ url: string; ratio: number; image?: HTMLImageElement }>();
  // Hold the old dimensions until the incoming image has a natural size.
  const ratio = $derived.by(() => {
    if (loaded && loaded.url === baseUrl) return loaded.ratio;
    const known = aspects.get(game);
    if (known && known.url === baseUrl) return known.ratio;
    return blend && baseUrl && loaded ? loaded.ratio : 5 / 7;
  });

  /** An image that kept the user waiting fades in over the placeholder; one from the cache is just there. */
  function develop(img: HTMLImageElement) {
    if (img.complete || reduced.current) return;
    const asked = performance.now();
    img.style.opacity = "0";
    const show = () => {
      img.style.opacity = "";
      if (performance.now() - asked > 60) img.animate([{ opacity: 0 }, { opacity: 1 }], { duration: MOTION.slow, easing: "ease-out" });
    };
    img.addEventListener("load", show, { once: true });
    return () => img.removeEventListener("load", show);
  }

  /** Adult covers stay blurred until revealed in the detail panel. */
  const hidden = $derived(game.nsfw && prefs.blurAdult && !library.revealed[game.id]);
  const displayUrl = $derived(upscale && !hidden ? resolvedCoverUrl(game.id, baseUrl) : baseUrl);

  // Re-evaluate when cover upscaling preferences or per-game overrides change while mounted.
  $effect(() => {
    if (!upscale || hidden || !inWindow) return;
    const rawUrl = baseUrl;
    const _mode = coverUpscaleMode(game.id);
    const _filter = prefs.coverFilter;
    const _global = prefs.filter;
    const _threshold = prefs.coverUpscaleThreshold;
    void [_mode, _filter, _global, _threshold];
    const dims = knownCoverDimensions(rawUrl);
    // A cleanup changes the displayed URL, but should not immediately rebuild it.
    if (dims) untrack(() => requestCoverUpscale(game.id, rawUrl, dims[0], dims[1]));
  });

  let deferredHue = $state.raw<{ url: string; value: number | undefined }>();
  let pendingHueImage: { url: string; image: HTMLImageElement } | undefined;
  const cachedTint = $derived.by(() => {
    if (!ontint || hidden || !loaded || loaded.url !== baseUrl || !loaded.image) {
      return { hit: false, hue: undefined as number | undefined };
    }
    return peekCoverHue(loaded.image, game);
  });
  $effect(() => {
    const ready = loaded;
    const url = baseUrl;
    const needsTileHue = !ontint && !!measure && appearance.floatingLibrary;
    const needsDetailHue = !!ontint && !cachedTint.hit;
    if (hidden || !ready || ready.url !== url || (!needsTileHue && !needsDetailHue)) {
      deferredHue = undefined;
      return;
    }
    if (deferredHue && deferredHue.url === url) return;
    const img = pendingHueImage?.url === url ? pendingHueImage.image : ready.image;
    if (!img) return;
    return scheduleHue(() => {
      if (ready.url !== baseUrl) return;
      deferredHue = { url: ready.url, value: coverHue(img, game) };
      if (pendingHueImage?.image === img) pendingHueImage = undefined;
    });
  });
  const hue = $derived(
    ontint
      ? (cachedTint.hit ? cachedTint.hue : deferredHue && deferredHue.url === baseUrl ? deferredHue.value : undefined)
      : (deferredHue && deferredHue.url === baseUrl ? deferredHue.value : undefined),
  );
  $effect(() => {
    const value = hue;
    untrack(() => ontint?.(value));
  });
  $effect(() => {
    const next = !baseUrl || hidden ? undefined : loaded?.url === baseUrl ? loaded.image : null;
    if (next !== null) untrack(() => onart?.(next));
  });
</script>

{#snippet photo(owner: { id: string; rawUrl: string; srcUrl: string })}
  <img
    {@attach develop}
    loading={lazy && !(windowed && scroller) ? "lazy" : "eager"} decoding="async" src={owner.srcUrl} alt="" draggable="false"
    onload={(event) => {
      const img = event.currentTarget;
      if (!(img instanceof HTMLImageElement) || !img.naturalHeight) return;
      if (owner.id !== game.id || owner.rawUrl !== baseUrl) return;
      if (owner.srcUrl === owner.rawUrl) {
        rememberCoverDimensions(owner.rawUrl, img.naturalWidth, img.naturalHeight);
      }
      const aspect = img.naturalWidth / img.naturalHeight;
      if (measure || hero) aspects.set(game, { url: owner.rawUrl, ratio: aspect });
      if (ontint || onart) {
        loaded = { url: owner.rawUrl, ratio: aspect, image: img };
      } else if (hero || measure) {
        // A remounted tile already has its hue. No queued task will clear
        // a second reference to the bitmap when it leaves the window again.
        pendingHueImage = measure && appearance.floatingLibrary && !hidden && deferredHue?.url !== owner.rawUrl
          ? { url: owner.rawUrl, image: img }
          : undefined;
        loaded = { url: owner.rawUrl, ratio: aspect };
      }
      measure?.(owner.rawUrl, aspect);
    }}
    onerror={(event) => {
      if (event.currentTarget instanceof HTMLImageElement) event.currentTarget.hidden = true;
      if (owner.id !== game.id || owner.rawUrl !== baseUrl) return;
      if (blend || onart) loaded = undefined;
      pendingHueImage = undefined;
      onart?.(undefined);
      measure?.(owner.rawUrl, 0);
    }}
  />
{/snippet}

<div
  bind:this={host}
  data-cover={game.id}
  class="cv"
  class:hero
  class:tile={!!measure}
  style:--cover-hue={baseUrl ? hue : placeholderHue(game.cover)}
  style:--ratio={hero ? ratio : undefined}
  class:gone={prefs.dimOfflineCards && game.offline === "missing"}
  class:unplugged={prefs.dimOfflineCards && (game.offline === "disk" || game.offline === "unlinked")}
  {style}
>
  <div
    class="art {game.cover}"
    class:placeholder={!baseUrl}
    class:blur={hidden}
  >
    {#if baseUrl && inWindow}
      {@const url = baseUrl}
      {@const shownUrl = displayUrl ?? url}
      {@const ownerId = game.id}
      {#if blend && !hidden}
        <!-- A new key even on A → B → A: resuming an outgoing image would
             skip its load event and leave B's dimensions on A. -->
        {@const frame = { id: ownerId, rawUrl: url, srcUrl: shownUrl }}
        {#key frame}
          <div class="frame" out:fade={{ duration: 210 }}>
            {@render photo(frame)}
          </div>
        {/key}
      {:else}
        {#key `${ownerId}|${url}`}
          {@const snap = { id: ownerId, rawUrl: url, srcUrl: shownUrl }}
          {@render photo(snap)}
        {/key}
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
    isolation: isolate;
    contain: layout style paint;
    box-shadow: 0 0 0 1px var(--line), 0 1px 2px rgba(0, 0, 0, 0.06);
    transition: transform 0.2s var(--ease-glide);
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
    border-radius: inherit;
    backface-visibility: hidden;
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
    backface-visibility: hidden;
    transition: filter 0.25s ease, transform 0.25s ease, opacity 0.2s ease;
  }
  .art:not(.blur) {
    border-radius: inherit;
  }
  /* The moving card already has a layer. On Android separate layers for
     the clip, art and image multiply texture use during a pinch. */
  :global(:root:is([data-platform="android"], [data-simulated])) .tile :is(.art, img) {
    backface-visibility: visible;
  }
  /* A quiet ground while a real cover loads: the bright placeholder would
     flash in every tile that scrolls into view. */
  .art:not(:where(.placeholder)) {
    background: linear-gradient(170deg, #a5b9cd, #5b7fa6);
  }
  .art.placeholder::after {
    content: "";
    position: absolute;
    inset: 0;
    background: linear-gradient(180deg, rgba(0, 0, 0, 0) 62%, rgba(0, 0, 0, 0.14));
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
    .cv, .art { transition: none; }
  }
</style>
