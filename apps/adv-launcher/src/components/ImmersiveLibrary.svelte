<script module lang="ts">
  // Kept while other screens are open: a cover that comes back from the launch
  // screen has to know its place before its image is there.
  const ratios = new Map<string, number>();
</script>

<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { libraryShortcutsBlocked } from "../lib/dialog-focus";
  import { onDestroy, tick, untrack } from "svelte";
  import { cubicInOut } from "svelte/easing";
  import { MediaQuery, SvelteMap } from "svelte/reactivity";
  import { fade, fly } from "svelte/transition";
  import { permissionBlocked } from "../lib/android-access.svelte";
  import { ambientSurface, imagePalette, slantSurface, solidSurface } from "../lib/cover-hue";
  import {
    BLEED,
    coverBox,
    IMMERSIVE_STAGE_MEDIA,
    immersiveArtUrl,
    isCompactLandscape,
    isUpright,
    paintLight,
    shelfHeight,
    type Light,
  } from "../lib/cover-light";
  import { expectedCoverNaturalWidth, knownCoverDimensions } from "../lib/cover-upscale.svelte";
  import { readPalette } from "../lib/cover-palette";
  import { bylineLabel, lastPlayedLabel, playTimeLabel } from "../lib/format";
  import { locale, t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { introChoice, setIntroChoice } from "../lib/intro-choice.svelte";
  import { introductions } from "../lib/metadata";
  import { nav } from "../lib/nav.svelte";
  import { prefs } from "../lib/prefs.svelte";
  import { theme } from "../lib/theme.svelte";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import type { Game } from "../lib/types";
  import { motionMs, reduced } from "../lib/reduced-motion";
  import { textLang } from "../lib/text-lang";
  import Cover from "./Cover.svelte";
  import DetailCover from "./DetailCover.svelte";
  import GameActions from "./GameActions.svelte";
  import Icon from "./Icon.svelte";
  import Introduction from "./Introduction.svelte";

  let {
    game,
    items,
    pick,
    browse,
    more,
    inspect,
    paused,
  }: {
    game: Game;
    items: Game[];
    pick: (game: Game) => void;
    browse: () => void;
    more: (game: Game, at?: { x: number; y: number } | HTMLElement | null) => void;
    inspect: () => void;
    paused: boolean;
  } = $props();
  const background = $derived(prefs.immersiveBackground);
  const index = $derived(items.findIndex((item) => item.id === game.id));
  let strip = $state<HTMLElement>();
  let actions = $state<HTMLElement>();
  let copy = $state<HTMLElement>();
  let direction = $state(1);
  let art = $state<HTMLImageElement>();
  let artForId = $state("");
  let artForUrl = $state<string | undefined>();
  // Large windows give the cover the height of the screen. The header in
  // GalleryLibrary makes room for it under the same condition.
  const large = new MediaQuery(IMMERSIVE_STAGE_MEDIA);
  const activeArtUrl = $derived(immersiveArtUrl(game, large.current));
  let duration = $state(0);
  let prevBackground = untrack(() => prefs.immersiveBackground);
  const washDuration = $derived.by(() => {
    if (reduced.current) return 0;
    if (background !== prevBackground) return Math.max(duration, 280);
    return duration;
  });
  $effect(() => {
    prevBackground = background;
  });
  let palette = $state.raw<ReturnType<typeof imagePalette>>();
  const hue = $derived(palette?.hue ?? "var(--hue)");
  // The theme sets light or dark, the cover the colors.
  const dark = $derived(theme.dark);
  const scheme = $derived(palette?.scheme(dark));
  const gradient = $derived.by(() => {
    if (!scheme) return `linear-gradient(oklch(${dark ? 0.32 : 0.79} .09 ${hue}), oklch(${dark ? 0.24 : 0.92} .045 ${hue}))`;
    const above = large.current ? isUpright(width, height) : height > width && width <= 620;
    if (background === "solid") return solidSurface(scheme, above);
    if (background === "beam") return slantSurface(scheme, above);
    return ambientSurface(scheme, above, background === "type");
  });
  const beams = [
    [
      [46, 24],
      [74, 4],
      [95, 29],
    ],
    [
      [40, 6],
      [52, 32],
      [102, 18],
    ],
    [
      [50, 10],
      [64, 3],
      [80, 32],
    ],
    [
      [36, 22],
      [70, 22],
      [96, 3],
    ],
  ] as const;
  let painted = $state.raw<{ id: string; url?: string | undefined; title: string; image?: HTMLImageElement | undefined }>({ id: "", title: "" });
  const rays = $derived(beams[Array.from(painted.id).reduce((v, c) => (v * 31 + c.charCodeAt(0)) >>> 0, 7) % 4]!);
  let request = 0;
  async function loaded(image: HTMLImageElement | undefined, id: string) {
    if (game.id !== id) return;
    const url = immersiveArtUrl(game, large.current);
    art = image;
    artForId = id;
    artForUrl = url;
    if (image?.naturalHeight) {
      const key = `${id}|${url ?? ""}`;
      if (ratios.size >= 128) ratios.delete(ratios.keys().next().value!);
      ratios.set(key, image.naturalWidth / image.naturalHeight);
    }
    if (image && painted.id === id && painted.url === url && palette) {
      painted = { id, url, title: game.title, image };
      return;
    }
    const serial = ++request;
    let next = image && imagePalette(image);
    if (image && !next) {
      const current = () => serial === request && game.id === id && immersiveArtUrl(game, large.current) === url;
      next = await readPalette(image, id, current);
      if (!current()) return;
    }
    const prev = untrack(() => palette);
    const angle = Math.abs((next?.hue ?? 0) - (prev?.hue ?? 0));
    duration =
      !prev || reduced.current ? 0 : 560 + Math.min(angle, 360 - angle) * 2;
    painted = { id, url, title: game.title, image };
    palette = next;
  }
  let w = $state(0),
    h = $state(0);
  const coverWidth = $derived.by(() => {
    const currentArt = art && artForId === game.id && artForUrl === activeArtUrl ? art : undefined;
    const ratio = currentArt
      ? currentArt.naturalWidth / currentArt.naturalHeight
      : (ratios.get(`${game.id}|${activeArtUrl ?? ""}`) ?? 5 / 7);
    const natural = currentArt
      ? expectedCoverNaturalWidth(
          game.id,
          activeArtUrl,
          currentArt.naturalWidth,
          currentArt.naturalHeight,
        )
      : 520;
    return Math.min(
      w,
      h * ratio,
      520,
      496 * ratio,
      Math.sqrt(Math.min(165000, w * h * 0.6) * ratio),
      natural * 1.06,
    );
  });
  let width = $state(0), height = $state(0);
  const stage = $derived({ width, height });
  const box = $derived.by(() => {
    const image = art && artForId === game.id && artForUrl === activeArtUrl ? art : undefined;
    const ratio = image
      ? image.naturalWidth / image.naturalHeight
      : (ratios.get(`${game.id}|${activeArtUrl ?? ""}`) ?? 5 / 7);
    const natural = image
      ? expectedCoverNaturalWidth(
          game.id,
          activeArtUrl,
          image.naturalWidth,
          image.naturalHeight,
        )
      : undefined;
    return coverBox(stage.width, stage.height, ratio, natural);
  });
  // The row of covers runs along the whole window, below every cover alike.
  const shelved = $derived(large.current && shelfHeight(stage.width, stage.height) > 0);
  let shelfWidth = $state(0);
  const arrowRoom = $derived(items.length > 1 ? 124 : 0);
  const shelfSpan = $derived(shelfWidth + arrowRoom);
  /** The game whose whole introduction is open. */
  let reading = $state("");
  $effect(() => {
    void game.id;
    reading = "";
  });
  const light = $derived<Light | null>(
    // Under Sunbeams, the slanted light guides a card on its own; only wide art melts into its own rays.
    // Under Glow and Type, the card's own soft ambient light guides it into the ground.
    // A dark cover in daytime sits over a deep dark floor, so its glow uses dark-ground light rather than pale fog.
    large.current && (background !== "beam" || box.melts) && palette && painted.image && painted.id === game.id && stage.width && background !== "solid"
      ? { stage, box, rays: palette.glow(dark || !!scheme?.deep), calm: background === "type", image: painted.image }
      : null,
  );
  function shine(canvas: HTMLCanvasElement) {
    $effect(() => {
      // While the next cover loads, this one keeps its light.
      if (light) paintLight(canvas, light);
    });
  }
  const showIntro = $derived(large.current || (width >= 621 && height >= 480));
  const intros = $derived(showIntro ? introductions(game, locale(), prefs.sourceOrder) : []);
  function stripWheel(e: WheelEvent) {
    if (!strip || Math.abs(e.deltaY) <= Math.abs(e.deltaX)) return;
    const max = strip.scrollWidth - strip.clientWidth;
    if (max <= 0) return;
    e.preventDefault();
    strip.scrollLeft += e.deltaY;
  }
  let coverClick: ReturnType<typeof setTimeout> | undefined;
  onDestroy(() => clearTimeout(coverClick));
  function clickCover(e: MouseEvent, target: Game) {
    if (e.target instanceof Element && e.target.closest("button")) return;
    clearTimeout(coverClick);
    if (e.detail >= 2) return;
    coverClick = setTimeout(() => {
      coverClick = undefined;
      if (game.id === target.id && !paused) inspect();
    }, 220);
  }
  function launchCover(e: MouseEvent, target: Game) {
    if (e.target instanceof Element && e.target.closest("button")) return;
    clearTimeout(coverClick);
    coverClick = undefined;
    if (!permissionBlocked(target) && !target.offline) nav.go({ name: "launch", gameId: target.id });
  }
  function step(delta: number) {
    if (items.length < 2) return;
    direction = delta;
    pick(items[(index + delta + items.length) % items.length]!);
  }
  $effect(() => {
    if (paused) return;
    return spatialNav.onTab((delta) => {
      if (document.querySelector(".intro-source-menu")) return false;
      step(delta);
      return true;
    });
  });
  const measured = new SvelteMap<string, number>();
  function tileRatio(item: Game) {
    const url = item.coverUrl ?? item.immersiveUrl;
    if (!url) return 5 / 7;
    const dims = knownCoverDimensions(url);
    return measured.get(url) ?? (dims ? dims[0] / dims[1] : ratios.get(`${item.id}|${url}`) ?? 5 / 7);
  }

  let lastSize = "";
  $effect(() => {
    const id = game.id;
    const currentIdx = index;
    const size = [width, height, shelfWidth].join("/");
    const resizing = size !== lastSize;
    lastSize = size;
    void tick().then(() => {
      if (!strip || game.id !== id) return;
      const tile = strip.children[currentIdx] as HTMLElement | undefined;
      if (tile)
        strip.scrollTo({
          left: tile.offsetLeft - (strip.clientWidth - tile.offsetWidth) / 2,
          behavior: reduced.current || resizing ? "instant" : "smooth",
        });
    });
  });
  function key(event: KeyboardEvent) {
    if (
      paused ||
      event.defaultPrevented ||
      event.altKey ||
      event.metaKey ||
      event.ctrlKey ||
      libraryShortcutsBlocked()
    )
      return;
    if (
      (event.key === "ArrowDown" || event.key === "ArrowUp") &&
      document.activeElement instanceof HTMLElement &&
      document.activeElement.matches(".intro.open p")
    ) {
      return;
    }
    if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
      step(event.key === "ArrowLeft" ? -1 : 1);
      event.preventDefault();
      return;
    }
    if (event.key !== "ArrowDown" && event.key !== "ArrowUp" && event.key !== "Enter") return;
    const choices = Array.from(actions?.querySelectorAll<HTMLButtonElement>("button") ?? []).filter(
      (el) => el.offsetWidth,
    );
    choices.sort((a, b) => Number(getComputedStyle(a).order) - Number(getComputedStyle(b).order));
    const active = choices.findIndex((el) => el === document.activeElement);
    // The introduction lies between the actions and the way out at the top.
    const unfold = copy?.querySelector<HTMLButtonElement>("[data-unfold]");
    if (event.key === "ArrowUp" && active === 0 && unfold) unfold.focus();
    else if (event.key === "Enter" && document.activeElement === unfold) return;
    else if (event.key === "ArrowUp" && active <= 0) browse();
    else if (event.key === "ArrowDown" || event.key === "ArrowUp")
      choices[Math.min(choices.length - 1, active + (event.key === "ArrowDown" ? 1 : -1))]?.focus();
    else if (device.canLaunch && event.key === "Enter" && document.activeElement === document.body && !event.repeat) choices[0]?.click();
    else return;
    event.preventDefault();
  }
  function swipe(node: HTMLElement) {
    let origin: { id: number; x: number; y: number } | undefined;
    const down = (e: PointerEvent) => {
      if (!e.isPrimary || e.button) return;
      if (e.target instanceof Element && e.target.closest(".intro.open p, button, a, input, [role=menu]")) return;
      origin = { id: e.pointerId, x: e.clientX, y: e.clientY };
    };
    const cancel = (e: PointerEvent) => {
      if (origin && e.pointerId === origin.id) origin = undefined;
    };
    const up = (e: PointerEvent) => {
      if (!origin || e.pointerId !== origin.id) return;
      const dx = e.clientX - origin.x,
        dy = e.clientY - origin.y;
      origin = undefined;
      if (Math.abs(dx) <= Math.max(50, Math.abs(dy))) return;
      step(dx < 0 ? 1 : -1);
      if (e.target instanceof Node && node.contains(e.target)) {
        const skip = (event: MouseEvent) => event.stopImmediatePropagation();
        node.addEventListener("click", skip, { once: true, capture: true });
        setTimeout(() => node.removeEventListener("click", skip, true), 300);
      }
    };
    node.addEventListener("pointerdown", down);
    window.addEventListener("pointerup", up);
    window.addEventListener("pointercancel", cancel);
    return {
      destroy() {
        node.removeEventListener("pointerdown", down);
        window.removeEventListener("pointerup", up);
        window.removeEventListener("pointercancel", cancel);
      },
    };
  }
</script>

<svelte:window onkeydown={key} />
<div class="immersed" class:dark class:large={large.current} class:tablet={large.current && isCompactLandscape(width, height)} class:melts={large.current && box.melts} class:shelved class:upright={large.current && isUpright(width, height)} class:deep={background !== "solid" && !!scheme?.deep} class:reading={reading === game.id}
  bind:clientWidth={width} bind:clientHeight={height}
  style:--from={large.current ? box.words + "px" : undefined}
  style:--arrows={large.current ? arrowRoom + "px" : undefined}
  style:--shelf={large.current ? shelfSpan + "px" : undefined} style:--ink-hue={hue} style:--tint={palette?.tint} style:--second-hue={palette?.second}
  style:--accent-fill={scheme?.accent?.fill} style:--on-accent={scheme?.accent?.ink} style:--duration={washDuration + "ms"}>
  <div class="sky" class:paused aria-hidden="true">
    {#key `${painted.id}|${background}`}
      <div class="wash" class:solid={background === "solid"} out:fade={{ duration: washDuration, easing: cubicInOut }}>
        <div class="colors" style:background={gradient}></div>
        {#if background === "beam"}
          <div
            class="beams"
            class:reverse={palette?.fromLeft}
            style:opacity={dark ? 0.17 : palette?.gray ? 0.62 : 0.46}
            style:--beam={dark ? palette?.beam : undefined}
          >
            {#each rays as ray, i}<i
                style:left={ray[0] + "%"}
                style:width={ray[1] + "%"}
                style:--distance={54 + i * 44 + "px"}
                style:animation-delay={-i * 4 + "s,0s"}
                style:animation-duration={13 + i * 5 + "s," + (washDuration + 260 + i * 160) + "ms"}
              ></i>{/each}
          </div>
        {:else if background === "type"}
          <div class="type">{painted.title}　{painted.title}　{painted.title}　{painted.title}　</div>
        {/if}
        {#if large.current && (background !== "beam" || box.melts) && painted.image && background !== "solid"}
          <canvas class="light" {@attach shine} style:inset="{-BLEED * 100}%"
            style:--bleed="{BLEED / (1 + 2 * BLEED) * 100}%"></canvas>
        {/if}
      </div>
    {/key}
  </div>
  <main class="stage" use:swipe>
    <div class="artbox" bind:clientWidth={w} bind:clientHeight={h}>
      {#key game.id}
        {@const id = game.id}
        {@const currentGame = game}
        <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
        <div
          class="art"
          style:width={(large.current ? box.width : coverWidth) + "px"}
          style:left={large.current ? box.x + "px" : undefined}
          style:top={large.current ? box.y + "px" : undefined}
          style:height={large.current ? box.height + "px" : undefined}
          onclick={(e) => clickCover(e, currentGame)}
          ondblclick={!device.canLaunch ? undefined : (e) => launchCover(e, currentGame)}
          in:fly={{ x: direction * (large.current ? 56 : 90), duration: motionMs(380) }}
          out:fly={{ x: -direction * (large.current ? 32 : 46), duration: motionMs(360) }}
        >
          <DetailCover {game} immersive={large.current} onart={(image) => loaded(image, id)} />
        </div>
      {/key}
      {#if items.length > 1}
        <button class="prev" aria-label={t("上一款游戏")} onclick={() => step(-1)}
          ><Icon name="chevron-left" /></button
        >
        <button class="next" aria-label={t("下一款游戏")} onclick={() => step(1)}
          ><Icon name="chevron-right" /></button
        >
      {/if}
    </div>
    <div class="copy" bind:this={copy}>
      <button class="title" onclick={inspect} aria-label={t("游戏详情")}>
        {#key game.id}
          <span class="words"
            ><strong lang={textLang(game.title)} data-title={game.id}>{game.title}</strong>
            <span>{bylineLabel(game.brand, game.year)}</span>
            <span>{lastPlayedLabel(game.lastPlayed, library.now)} · {playTimeLabel(game.playMinutes)}</span></span
          >
        {/key}
      </button>
      {#if intros.length}{#key game.id}<Introduction {intros} compact={!large.current} selected={introChoice(game.id)} onselect={(key) => setIntroChoice(game.id, key)} ontoggle={(open) => (reading = open ? game.id : "")} />{/key}{/if}
      <div bind:this={actions}>
        <GameActions {game} variant="immersive">
          <button class="ghost" aria-label={t("更多操作")} onclick={(e) => more(game, e.currentTarget)}>
            <Icon name="more" /><span>{t("更多操作")}</span>
          </button>
        </GameActions>
      </div>
    </div>
  </main>
  <div class="strip" bind:this={strip} bind:offsetWidth={shelfWidth} onwheel={stripWheel}>
    {#each items as item, i (item.id)}
      <button
        style:--ratio={tileRatio(item)}
        aria-pressed={item.id === game.id}
        aria-label={item.title}
        title={item.title}
        onclick={() => {
          direction = i < index ? -1 : 1;
          pick(item);
        }}
      >
        <Cover game={item} hero measure={(url, ratio) => { if (ratio) measured.set(url, ratio); }}
          lazy={Math.abs(i - index) > 6} windowed />
      </button>
    {/each}
  </div>
</div>

<style>
  .immersed {
    position: absolute;
    inset: 0;
    display: flex;
    flex-direction: column;
    --ink: oklch(0.28 calc(0.06 * var(--tint, 1)) var(--ink-hue));
    --accent-fill: oklch(0.46 calc(0.145 * var(--tint, 1)) var(--ink-hue));
    /* The other color of the cover, for a small mark only. */
    --second: oklch(0.55 calc(0.17 * var(--tint, 1)) var(--second-hue, var(--ink-hue)));
    --on-accent: white;
    --float: var(--float-surface);
    --float-hover: var(--float-surface-hover);
    --float-ink: var(--float-surface-fg);
    --accent: var(--accent-fill);
    --fg: var(--ink);
    /* Three steps of the one color. */
    --fg2: oklch(0.36 calc(0.075 * var(--tint, 1)) var(--ink-hue));
    --fg3: oklch(0.37 calc(0.075 * var(--tint, 1)) var(--ink-hue));
    color: var(--ink);
    transition: color calc(var(--duration) * 0.26) ease calc(var(--duration) * 0.3);
  }
  .dark {
    --ink: white;
    --accent-fill: oklch(0.87 calc(0.085 * var(--tint, 1)) var(--ink-hue));
    --second: oklch(0.84 calc(0.12 * var(--tint, 1)) var(--second-hue, var(--ink-hue)));
    --fg2: oklch(0.93 calc(0.03 * var(--tint, 1)) var(--ink-hue));
    --fg3: oklch(0.9 calc(0.04 * var(--tint, 1)) var(--ink-hue));
    --on-accent: #152337;
  }
  .sky,
  .wash,
  .beams {
    position: absolute;
    inset: 0;
    overflow: hidden;
    pointer-events: none;
  }
  .sky,
  .wash {
    contain: strict;
    isolation: isolate;
  }
  .sky.paused .colors,
  .sky.paused .beams i,
  .sky.paused .type {
    animation-play-state: paused;
  }
  .colors {
    position: absolute;
    inset: -7%;
  }
  .words {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    min-width: 0;
    gap: 3px;
  }
  .words > span {
    color: var(--fg2);
  }
  .words > span:last-child {
    color: var(--fg3);
  }
  .copy :global(.fav.on svg) {
    color: var(--second);
  }
  .solid .colors {
    inset: 0;
  }
  /* Framed card glow is pure light: screen blending only brightens and never muddies complementary hues. */
  .large:not(.melts) .light {
    mix-blend-mode: screen;
  }
  /* At night or over a daytime dark-cover floor, keep the cover's glow from washing into the words beside it. */
  .dark.melts:not(.upright) .light {
    mask-image: linear-gradient(to right, #0004 calc(var(--bleed) + var(--from) - 40px), #000 calc(var(--bleed) + var(--from) + 180px));
  }
  :is(.dark, .deep).large:not(.melts):not(.upright) .light {
    mask-image: linear-gradient(to right, #0002 calc(var(--bleed) + var(--from) - 120px), #000 calc(var(--bleed) + var(--from) + 40px));
  }
  .wash:not(:last-child) {
    z-index: 1;
  }
  .beams,
  .type {
    z-index: 2;
  }
  .reverse {
    transform: scaleX(-1);
  }
  .beams i {
    position: absolute;
    height: 100%;
    transform-origin: top;
    transform: skewX(-32deg);
    background: linear-gradient(var(--beam, white), color-mix(in srgb, var(--beam, white) 27%, transparent));
  }
  .type {
    position: absolute;
    top: 9%;
    font-size: 46vh;
    font-weight: 900;
    line-height: 1.35;
    white-space: pre;
    color: oklch(0.45 calc(0.08 * var(--tint, 1)) var(--ink-hue) / 0.085);
  }
  .dark .type {
    color: oklch(0.92 calc(0.06 * var(--tint, 1)) var(--ink-hue) / 0.08);
  }
  @media (prefers-reduced-motion: no-preference) {
    .type {
      will-change: transform;
      animation: roll 90s linear infinite;
    }
    .beams i {
      will-change: transform;
      animation:
        drift ease-in-out infinite alternate,
        beam-in cubic-bezier(0.2, 0.7, 0.2, 1) both;
    }
    .wash:not(.solid) .colors {
      will-change: transform;
      animation: light 26s ease-in-out infinite alternate;
    }
    .words {
      animation: words 0.4s cubic-bezier(0.2, 0.8, 0.25, 1) calc(var(--duration) * 0.38) both;
    }
    .title {
      transition:
        opacity 0.18s ease,
        transform 0.18s ease;
    }
    .copy :global(.immersive .primary) {
      transition:
        background-color calc(var(--duration) * 0.26) ease calc(var(--duration) * 0.3),
        color calc(var(--duration) * 0.26) ease calc(var(--duration) * 0.3),
        filter 0.15s,
        box-shadow 0.18s,
        transform 0.18s;
    }
    .prev,
    .next {
      transition:
        transform 0.22s,
        background-color 0.22s;
    }
    @media (hover: hover) {
      .title:hover {
        opacity: 0.76;
        transform: translateY(-1px);
      }
      .prev:hover {
        transform: translateX(-3px);
        background: var(--float-hover);
      }
      .next:hover {
        transform: translateX(3px);
        background: var(--float-hover);
      }
      .strip button:not([aria-pressed="true"]):hover {
        transform: translateY(-4%);
      }
    }
  }
  @keyframes roll {
    to {
      translate: -50% 0;
    }
  }
  @keyframes drift {
    from {
      translate: -9px 0;
    }
    to {
      translate: 11px 0;
    }
  }
  @keyframes light {
    from {
      transform: translate(-2.5%, -2%);
    }
    to {
      transform: translate(2.5%, 2%);
    }
  }
  @keyframes words {
    from {
      transform: translateY(14px);
      opacity: 0;
    }
  }
  @keyframes beam-in {
    from {
      transform: translateX(var(--distance)) skewX(-32deg);
    }
    to {
      transform: skewX(-32deg);
    }
  }
  .stage {
    position: relative;
    z-index: 1;
    grid-template-rows: minmax(0, 1fr);
    flex: 1;
    min-height: 0;
    display: grid;
    grid-template-columns: 44% 56%;
    padding: calc(var(--safe-top) + clamp(66px, 10vh, 94px)) 4% 2vh;
    align-items: center;
    touch-action: pan-y;
    user-select: none;
  }
  .artbox {
    position: relative;
    display: grid;
    place-items: center;
    height: 100%;
    min-height: 0;
    margin: 0 12%;
    /* The cover stands at the right in every width, the words at the left. */
    order: 1;
  }
  .art {
    position: absolute;
    display: grid;
    place-items: center;
    cursor: pointer;
  }
  .art :global(.cv.hero) {
    width: 100%;
    border-radius: clamp(9px, 1.6vh, 18px);
    /* Black or blue would look dirty on a warm ground. */
    box-shadow: 0 20px 36px -14px oklch(0.24 calc(0.06 * var(--tint, 1)) var(--ink-hue) / 0.42);
  }
  button {
    font: inherit;
    background: none;
    border: none;
    padding: 0;
    color: inherit;
    cursor: pointer;
  }
  button:focus-visible {
    outline: 3px solid var(--ink);
    outline-offset: 3px;
  }
  .prev,
  .next {
    position: absolute;
    top: calc(50% - 22px);
    width: 44px;
    height: 44px;
    border-radius: 50%;
    display: grid;
    place-items: center;
    background: var(--float);
    color: var(--float-ink);
  }
  .prev {
    left: -14%;
  }
  .next {
    right: -14%;
  }
  .copy {
    max-height: 100%;
    overflow: auto;
    padding: 8px 10px;
    box-sizing: border-box;
    scrollbar-width: none;
  }
  .title {
    display: grid;
    grid-template-columns: minmax(0, 1fr);
    min-width: 0;
    width: 100%;
    text-align: left;
    gap: 3px;
    font-size: 15px;
    margin-bottom: 24px;
    max-width: 100%;
    overflow-wrap: break-word;
  }
  strong {
    min-width: 0;
    max-width: 100%;
    font-size: clamp(26px, min(3.4vw, 5.6vh), 56px);
    font-weight: 850;
    letter-spacing: -0.02em;
    /* Keep room for descenders in line-height rather than bottom padding,
       which would expose the top edge of a clamped next line. */
    line-height: 1.22;
    margin-bottom: 12px;
    display: -webkit-box;
    line-clamp: 3;
    -webkit-line-clamp: 3;
    -webkit-box-orient: vertical;
    overflow: hidden;
    overflow-wrap: break-word;
    line-break: strict;
  }
  /* Chinese system fonts end at semibold; Japanese ones have the weight asked for. */
  strong:lang(zh) {
    -webkit-text-stroke: 0.018em currentColor;
    paint-order: stroke fill;
    letter-spacing: 0;
  }
  .copy :global(.game-actions.immersive) {
    display: flex;
    flex-direction: column;
    align-items: stretch;
    gap: 5px;
    width: min(320px, 100%);
  }
  .copy :global(.immersive > button) {
    height: clamp(40px, 6.1vh, 56px);
    flex: none;
    width: 100%;
    display: flex;
    gap: 15px;
    align-items: center;
    justify-content: flex-start;
    border-radius: 40px;
    padding: 0 24px;
    box-sizing: border-box;
    font-size: 16px;
    color: inherit;
    background: transparent;
  }
  .copy :global(.immersive .primary) {
    height: clamp(48px, 7.6vh, 68px);
    background: var(--accent-fill);
    color: var(--on-accent);
    box-shadow:
      0 0 0 3px white,
      0 10px 25px -8px #20305055;
    font-weight: 700;
    font-size: 18px;
  }
  .copy :global(.saves), .copy :global(.review) {
    order: 1;
  }
  .copy :global(.settings) {
    order: 2;
  }
  .copy :global(.fav) {
    order: 3;
  }
  .copy :global(.ghost:last-child) {
    order: 4;
  }
  .copy :global(.ghost:hover),
  .copy :global(.ghost:focus-visible) {
    background: color-mix(in srgb, var(--float) 50%, transparent);
  }
  .strip {
    z-index: 1;
    position: relative;
    display: flex;
    align-items: center;
    flex: none;
    gap: clamp(9px, 1.1vw, 16px);
    padding: 0 5vw var(--safe-bottom);
    --strip-h: clamp(83px, 19vh, 202px);
    height: var(--strip-h);
    overflow: auto hidden;
    scrollbar-width: none;
    background: linear-gradient(transparent, #ffffff58);
  }
  .dark .strip {
    background: linear-gradient(transparent, #0003);
  }
  /* WebKit before 18.2 does not know scrollbar-width. */
  .strip::-webkit-scrollbar,
  .copy::-webkit-scrollbar {
    display: none;
  }
  .strip button {
    flex: none;
    height: calc(var(--strip-h) * 0.62);
    width: calc(var(--strip-h) * 0.62 * var(--ratio, 0.7143));
    opacity: 0.72;
    transition:
      transform 0.25s,
      opacity 0.25s,
      box-shadow 0.25s ease;
    border-radius: 10px;
  }
  .strip :global(.cv.hero) {
    width: 100%;
    aspect-ratio: auto;
    height: 100%;
    border-radius: 9px;
  }
  .strip button:hover {
    opacity: 1;
  }
  .strip button[aria-pressed="true"] {
    opacity: 1;
    transform: translateY(-6%) scale(1.06);
    box-shadow:
      0 0 0 3px white,
      0 0 0 7px var(--accent-fill);
  }
  /* The cover stands at the right and lights the whole screen; the words, the
     actions and the strip share the left. */
  .light {
    position: absolute;
    width: calc(100% + 24%);
    height: calc(100% + 24%);
    z-index: 3;
  }
  .large .stage {
    position: static;
    display: flex;
    align-items: flex-end;
    padding: calc(var(--safe-top) + clamp(66px, 11vh, 110px)) 0 clamp(12px, 2.4vh, 28px) max(var(--safe-left), var(--edge));
  }
  .large .artbox {
    position: absolute;
    inset: 0;
    margin: 0;
    pointer-events: none;
  }
  .large .art {
    pointer-events: auto;
  }
  .large:not(.melts) .art :global(.cv.hero) {
    border-radius: clamp(8px, 1.4vh, 14px);
    --lift: calc(0.08 * var(--tint, 1)) var(--ink-hue);
    box-shadow:
      0 1px 2px oklch(0.4 var(--lift) / 0.14),
      0 8px 18px -6px oklch(0.4 var(--lift) / 0.16),
      0 34px 60px -24px oklch(0.4 var(--lift) / 0.3);
  }
  .dark.large:not(.melts) .art :global(.cv.hero) {
    box-shadow:
      0 2px 6px #00000040,
      0 30px 60px -22px #00000080;
  }
  /* Wide art has no edge: it goes over into the light. The mask is on the
     cover itself, so it stays on while the cover flies to the launch screen. */
  .melts .art :global(.cv.hero) {
    height: 100%;
    aspect-ratio: auto;
    border-radius: 0;
    box-shadow: none;
    mask-image: linear-gradient(to right, transparent 1%, #000 16%), linear-gradient(#000 90%, transparent 99.5%);
    mask-composite: intersect;
  }
  .melts .art :global(.cv.hero img) {
    object-fit: cover;
    object-position: center;
  }
  .shelved.melts .art :global(.cv.hero) {
    mask-image: linear-gradient(to right, transparent 0.5%, #0004 4.5%, #000b 9%, #000 13.5%), linear-gradient(#000 89%, transparent 99.5%);
  }
  .tablet.shelved.melts .art :global(.cv.hero) {
    mask-image: linear-gradient(to right, transparent 1%, #0001 8%, #0006 15%, #000c 21%, #000 27%), linear-gradient(#000 89%, transparent 99.5%);
  }
  /* Center copy against the framed portrait card on 4:3 tablets so the upper-left does not sit empty. */
  .tablet:not(.melts) .stage {
    align-items: center;
    padding-top: calc(var(--safe-top) + clamp(64px, 9.4vh, 92px));
    padding-bottom: clamp(18px, 2.6vh, 28px);
  }
  .tablet .copy {
    width: calc(var(--from) - max(var(--safe-left), var(--edge)) - clamp(14px, 2vw, 28px));
  }
  .tablet.melts .stage {
    padding-bottom: clamp(20px, 3.6vh, 38px);
  }
  /* As wide as the screen, it only goes over into the words below. */
  .upright.melts .art :global(.cv.hero) {
    mask-image: linear-gradient(#000 80%, transparent 99.5%);
  }
  .large .copy {
    container-type: inline-size;
    position: relative;
    z-index: 2;
    display: flex;
    flex-direction: column;
    box-sizing: border-box;
    width: calc(var(--from) - max(var(--safe-left), var(--edge)) - clamp(20px, 3vw, 64px));
    max-width: 760px;
    padding: 8px 6px;
    overflow: visible;
  }
  .large .title {
    flex: none;
    font-size: clamp(14px, 1.8vh, 20px);
    margin-bottom: clamp(12px, 2vh, 20px);
  }
  .large .copy :global(.notice) {
    margin-block: 0 18px !important;
  }
  .large strong {
    text-wrap: balance;
    font-size: clamp(30px, min(4.2vw, 7.6vh, 11.4cqi), 84px);
  }
  /* The whole story grows up over the cover, which steps back meanwhile. */
  .upright .art { transition: opacity var(--motion-panel) var(--ease-glide); }
  .upright.reading .art { opacity: .1; }
  .upright strong {
    line-clamp: 2;
    -webkit-line-clamp: 2;
  }
  .large .copy :global(.game-actions.immersive) {
    flex-direction: row;
    align-items: center;
    width: auto;
    margin-top: 0;
    gap: 10px;
  }
  .large .copy :global(.immersive > button) {
    width: clamp(46px, 6.4vh, 58px);
    height: clamp(46px, 6.4vh, 58px);
    justify-content: center;
    padding: 0;
    background: var(--float);
    color: var(--float-ink);
  }
  .large .copy :global(.immersive > button:not(.primary):hover) {
    background: var(--float-hover);
  }
  .large .copy :global(.immersive > .primary) {
    flex: none;
    width: auto;
    height: clamp(52px, 7.4vh, 68px);
    padding: 0 22px;
    margin-right: 6px;
    gap: 11px;
    background: var(--accent-fill);
    color: var(--on-accent);
  }
  .large .copy :global(.immersive > :is(.saves, .review)) {
    width: auto;
    padding: 0 14px;
    gap: 7px;
  }
  .large .copy :global(.immersive > .ghost:not(.saves, .review) span) {
    display: none;
  }
  .large .copy :global(.immersive:not(:lang(zh)) > .primary) {
    font-size: 16px;
    padding: 0 18px;
    gap: 8px;
  }
  @container (max-width: 650px) {
    .large .copy :global(.immersive > .review) {
      width: clamp(46px, 6.4vh, 58px);
      padding: 0;
    }
    .large .copy :global(.immersive > .review span) { display: none; }
  }
  .large .strip {
    box-sizing: border-box;
    width: max-content;
    max-width: calc(var(--from) - var(--arrows, 124px));
    --strip-h: clamp(96px, 16vh, 170px);
    margin-bottom: clamp(8px, 2.6vh, 30px);
    padding: 0 54px 0 calc(max(var(--safe-left), var(--edge)) + 6px);
    background: none;
    mask-image: linear-gradient(to right, transparent, #000 calc(var(--edge) * .8), #000 calc(100% - 56px), transparent);
  }
  /* By day the ground of a dark cover ends nearly black beside the strip, under the arrows too. */
  .deep.large:not(.upright) .prev,
  .deep.large:not(.upright) .next {
    background: #fff3;
    color: white;
  }
  .shelved .strip {
    max-width: calc(100% - var(--arrows, 124px) - var(--safe-right));
    padding-right: 58px;
  }
  .large .prev,
  .large .next {
    pointer-events: auto;
    top: auto;
    left: auto;
    right: calc(100% - var(--shelf) + 26px);
    bottom: calc(clamp(96px, 16vh, 170px) / 2 + clamp(8px, 2.6vh, 30px) - 22px);
  }
  .large .prev {
    right: calc(100% - var(--shelf) + 78px);
  }
  .melts .copy :global(.immersive > .saves) {
    width: clamp(46px, 6.4vh, 58px);
    padding: 0;
  }
  .melts .copy :global(.immersive > .saves span) {
    display: none;
  }
  @container (max-width: 630px) {
    .large .copy :global(.immersive > .primary) {
      padding: 0 18px;
      font-size: 16px;
      gap: 8px;
    }
    .large .copy :global(.immersive > .saves) {
      width: clamp(46px, 6.4vh, 58px);
      padding: 0;
    }
    .large .copy :global(.immersive > .saves span) {
      display: none;
    }
  }
  @container (max-width: 730px) {
    .large .copy :global(.immersive:not(:lang(zh)) > .saves) {
      width: clamp(46px, 6.4vh, 58px);
      padding: 0;
    }
    .large .copy :global(.immersive:not(:lang(zh)) > .saves span) { display: none; }
  }
  @container (max-width: 530px) {
    .large .copy :global(.game-actions.immersive) {
      gap: 6px;
    }
    .large .copy :global(.immersive > button) {
      width: clamp(40px, 5.6vh, 46px);
      height: clamp(40px, 5.6vh, 46px);
    }
    .large .copy :global(.immersive > .primary) {
      height: clamp(46px, 6.4vh, 54px);
      padding: 0 18px;
      margin-right: 2px;
      font-size: 15px;
      flex-shrink: 1;
    }
    .large .copy :global(.immersive > .primary span) { white-space: normal; text-wrap: balance; }
  }
  @container (max-width: 440px) {
    .large .copy :global(.immersive > .primary svg) { display: none; }
    .large .copy :global(.immersive > .primary:not(:lang(zh))) { padding: 0 8px; }
  }
  @container (max-width: 375px) {
    .large .copy :global(.immersive > .settings) { display: none; }
  }
  @media (max-height: 610px), (max-width: 740px), (max-width: 859px) and (max-height: 959px) {
    .stage {
      padding: calc(var(--safe-top) + 58px) 3% 6px;
      grid-template-columns: 51% 49%;
    }
    .copy :global(.game-actions.immersive) {
      flex-direction: row;
      align-items: center;
      width: 100%;
      gap: 7px;
    }
    .copy :global(.immersive > button) {
      height: 44px;
      width: 44px;
      justify-content: center;
      padding: 0;
      background: var(--float);
      color: var(--float-ink);
    }
    .copy :global(.immersive .primary) {
      height: 48px;
      width: auto;
      flex: 1;
      padding-inline: 8px;
      font-size: 15px;
      background: var(--accent-fill);
      color: var(--on-accent);
      gap: 6px;
    }
    .copy :global(.immersive .primary span) { white-space: normal; text-wrap: balance; }
    @container (max-width: 290px) {
      .copy :global(.immersive .primary svg) { display: none; }
      .copy :global(.immersive > button:not(.primary)) { width: 38px; height: 38px; }
    }
    .copy :global(.ghost span) { display: none; }
    @container (max-width: 350px) {
      .copy :global(.immersive > .settings) { display: none; }
    }
    @container (max-width: 385px) {
      .copy :global(.immersive .primary:not(:lang(zh)) svg) { display: none; }
      .copy :global(.immersive .primary:lang(ja) span) { font-size: 14px; }
    }
    .title {
      font-size: 12px;
      margin-bottom: 12px;
    }
    strong {
      font-size: clamp(22px, 3.5vw, 32px);
      margin-bottom: 6px;
    }
    .prev,
    .next {
      width: 36px;
      height: 36px;
      top: calc(50% - 18px);
    }
    .strip {
      gap: 10px;
      --strip-h: clamp(68px, 19vh, 126px);
    }
  }
  /* Keep the actions above the cover strip even on short landscape phones. */
  @media (orientation: landscape) and (max-height: 479px) {
    .copy { padding-block: 4px; }
    .title { margin-bottom: 8px; }
    .words { gap: 1px; }
    .words > span { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
    strong {
      font-size: clamp(18px, 5.6vh, 24px);
      margin-bottom: 2px;
      -webkit-line-clamp: 2;
      line-clamp: 2;
    }
    .copy :global(.game-actions.immersive) { margin-top: 0; }
    .strip { --strip-h: clamp(56px, 17vh, 78px); }
  }
  @media (orientation: landscape) and (max-height: 365px) {
    .title { line-height: 1.2; }
    strong { -webkit-line-clamp: 1; line-clamp: 1; }
    .copy :global(.immersive .primary) { height: 44px; }
  }
  @media (max-width: 620px) and (orientation: portrait) {
    .stage {
      grid-template-columns: 100%;
      grid-template-rows: minmax(0, 1fr) auto;
      gap: 14px;
      padding: calc(var(--safe-top) + 72px) 5% 10px;
    }
    .artbox {
      order: 0;
    }
    .copy {
      max-height: max(32vh, 192px);
    }
    .title {
      text-align: center;
      width: 100%;
    }
    strong {
      font-size: clamp(23px, 6vw, 32px);
      line-clamp: 2;
      -webkit-line-clamp: 2;
    }
    .strip {
      --strip-h: 14vh;
    }
  }
  @media (max-width: 360px), (min-width: 621px) and (max-width: 700px) {
    .copy :global(.immersive > button:not(.primary)) {
      width: 38px;
      height: 38px;
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .immersed,
    .immersed :global(button) {
      transition: none;
    }
  }
</style>
