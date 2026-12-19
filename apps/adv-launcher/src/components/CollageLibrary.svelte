<script lang="ts">
  import { onDestroy, onMount, tick, untrack } from "svelte";
  import { MediaQuery, SvelteMap } from "svelte/reactivity";
  import { fly } from "svelte/transition";
  import "../collage.css";
  import { permissionBlocked } from "../lib/android-access.svelte";
  import { adjacentCard, cardDrag } from "../lib/card-drag";
  import { spread, followScroll } from "../lib/collage-motion";
  import { stickers, variation } from "../lib/collage";
  import { gridZoom } from "../lib/grid-zoom";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { prefs, savePrefs, type Accent } from "../lib/prefs.svelte";
  import { bylineLabel, lastPlayedLabel, playTimeLabel } from "../lib/format";
  import { fadeOnFilter, resize } from "../lib/reflow";
  import type { Game, LibraryFilter } from "../lib/types";
  import Cover from "./Cover.svelte";
  import GameActions from "./GameActions.svelte";
  import Icon from "./Icon.svelte";

  let {
    items,
    selected,
    pick,
    more,
    clear,
    inspect,
    paused,
    query,
    filter,
    preview = $bindable(),
    overlap = $bindable(),
  }: {
    items: Game[];
    selected: Game | undefined;
    pick: (game: Game) => void;
    more: (game: Game) => void;
    clear: () => void;
    inspect: () => void;
    paused: boolean;
    query: string;
    filter: LibraryFilter;
    preview: string[] | null;
    overlap: number;
  } = $props();
  const small = new MediaQuery("(max-width: 700px), (max-height: 510px)");
  const reduced = new MediaQuery("(prefers-reduced-motion: reduce)");
  const systemDark = new MediaQuery("(prefers-color-scheme: dark)");
  const dark = $derived(prefs.theme === "dark" || (prefs.theme === "system" && systemDark.current));
  const snow = $derived(prefs.accent === "blue" && dark);
  const ratios = new SvelteMap<string, number>();
  let board = $state<HTMLElement>();
  let scroller = $state<HTMLElement>();
  let width = $state(0),
    sceneHeight = $state(0);
  let zoom = $state<number>();
  // Pinches anchor at the fingers. Toolbar and keyboard changes keep the
  // first visible sticker in view while the shelf rearranges around it.
  let scale = $state(prefs.stickerScale);
  let tidy = $state(prefs.tidyCollage);
  $effect(() => {
    const nextScale = prefs.stickerScale,
      nextTidy = prefs.tidyCollage;
    if (nextScale === scale && nextTidy === tidy) return;
    const apply = () => {
      scale = nextScale;
      tidy = nextTidy;
    };
    void arrange(apply);
  });
  let art = $state.raw<typeof import("../lib/collage-art.js")>();
  onMount(() => {
    void import("../lib/collage-art.js").then((module) => (art = module));
  });
  const draw = $derived(art?.illustrations(small.current));
  export function scenePreview(accent: Accent) {
    return draw?.preview(accent, dark);
  }

  const captions = $derived(!small.current && prefs.cardText !== "hidden");
  const tiles = $derived(items.map((g) => ({ id: g.id, ratio: ratios.get(g.coverUrl ?? "") ?? 5 / 7 })));
  const layout = $derived(
    stickers(
      tiles,
      Math.max(width, 220),
      small.current,
      tidy,
      prefs.librarySort === "recent" && !query,
      captions,
      zoom ?? scale,
    ),
  );
  // Limit the size of a single SVG texture on very long shelves.
  const repeats = $derived(Math.max(1, Math.ceil(sceneHeight / 3600)));
  const tileHeight = $derived(Math.round(sceneHeight / repeats));
  const textureHeight = $derived(
    Math.min(3600, Math.ceil((tileHeight * (small.current ? 390 : 1280)) / Math.max(300, width) / 64) * 64),
  );
  const cats = $derived.by(() => {
    if (prefs.accent !== "graphite" || !draw || !width) return [];
    const positions = Object.fromEntries(items.map((g, i) => [g.id, layout.positions[i]!]));
    return draw.cats(items.slice(0, 100), positions, layout.border, dark);
  });
  const flower = $derived(
    "polygon(" +
      Array.from({ length: 144 }, (_, i) => {
        const a = (Math.PI * i) / 72,
          r = 46 + 3.8 * Math.cos(a * 12);
        return `${50 + r * Math.cos(a)}% ${50 + r * Math.sin(a)}%`;
      }).join(",") +
      ")",
  );
  const layers = $derived([
    ["far", small.current ? 26 : 46, 0.8, 1.9, 0.7, 34, 11],
    ["mid", small.current ? 13 : 20, 1.8, small.current ? 3.1 : 3.8, 0.92, 21, 8],
    ["near", small.current ? 4 : 6, 3.6, small.current ? 4.6 : 6, 1, 13, 6],
  ] as const);
  function ratio(url: string, value: number) {
    if (value > 0) ratios.set(url, value);
  }
  // Scrolling only parks the player. A cleared selection must never be
  // reconstructed by a delayed scroll event.
  let moving = $state(false);
  let touching = $state(false);
  let revealing = false;
  let idle: ReturnType<typeof setTimeout> | undefined;
  const parked = $derived(moving || !!preview || zoom !== undefined);
  function settle() {
    clearTimeout(idle);
    if (touching && moving) return;
    idle = setTimeout(() => {
      moving = false;
      revealing = false;
    }, 420);
  }
  function scroll(e: Event & { currentTarget: HTMLElement }) {
    const progress = Math.min(1, Math.max(0, e.currentTarget.scrollTop / (small.current ? 32 : 48)));
    overlap = progress * progress * (3 - 2 * progress);
    if (!selected || paused) return;
    if (!revealing) moving = true;
    settle();
  }
  // Wheel and touch input continue at the ends of the shelf, even when
  // the browser stops emitting scroll events.
  function userScroll() {
    revealing = false;
    if (!selected || paused) return;
    moving = true;
    settle();
  }
  function touch(e: TouchEvent) {
    touching = !!e.touches.length;
    if (moving) settle();
  }
  function reveal() {
    // Scrolling a newly selected sticker into view belongs to the selection.
    moving = false;
    revealing = true;
    settle();
  }
  onDestroy(() => clearTimeout(idle));
  function select(game: Game) {
    if (game.id === selected?.id) {
      clear();
      return;
    }
    reveal();
    pick(game);
    void tick().then(() =>
      board
        ?.querySelector<HTMLElement>(".chosen")
        ?.scrollIntoView({ block: "nearest", behavior: reduced.current ? "instant" : "smooth" }),
    );
  }
  function keys(e: KeyboardEvent) {
    if (
      paused ||
      !board ||
      e.defaultPrevented ||
      e.altKey ||
      e.metaKey ||
      e.ctrlKey ||
      e.target instanceof HTMLInputElement ||
      document.querySelector(".add-game .options")
    )
      return;
    if (e.key.startsWith("Arrow")) {
      const focus = document.activeElement?.closest<HTMLElement>("[data-id]")?.dataset.id;
      const start = items.findIndex((item) => item.id === (focus ?? selected?.id));
      const index = start < 0 ? 0 : adjacentCard(board, start, e.key);
      const card = board.children[index] as HTMLElement | undefined;
      if (!card) return;
      e.preventDefault();
      reveal();
      card.focus();
      pick(items[index]!);
    } else if (
      e.key === "Enter" &&
      selected &&
      !e.repeat &&
      (document.activeElement === document.body || document.activeElement?.closest(".sticker.chosen"))
    ) {
      e.preventDefault();
      document.querySelector<HTMLButtonElement>(".player .primary")?.click();
    }
  }
  function blank(e: MouseEvent) {
    if (!paused && (e.target === board || e.target === board?.parentElement || e.target === scroller)) clear();
  }
  function move(ids: string[], id: string) {
    library.move(ids, id);
    const game = library.get(id);
    if (game) pick(game);
  }
  async function arrange(apply: () => void, at?: { x: number; y: number }) {
    if (!board || !scroller) return apply();
    const before = scroller.scrollTop;
    await resize(board, scroller, apply, at);
    if (scene && scroller && !reduced.current) followScroll(scene, scroller.scrollTop - before);
  }
  function pinch(scale: number, at: { x: number; y: number }) {
    if (!board || !scroller) return;
    const density = Math.min(1.55, Math.max(0.65, prefs.stickerScale * scale));
    void arrange(() => (zoom = density), at);
  }
  function finishPinch() {
    if (!zoom) return;
    scale = prefs.stickerScale = Math.round(zoom * 20) / 20;
    zoom = undefined;
    savePrefs();
  }
  type Frame = { key: string; image: string; height: number; texture: number; compact: boolean };
  let current = $state.raw<Frame>();
  let previous = $state.raw<Frame>();
  let scene = $state<HTMLElement>();
  let burst = $state<HTMLElement>();
  let origin: { x: number; y: number } | undefined;
  let serial = 0;
  let stopMotion: (() => void) | undefined;
  function remember(e: MouseEvent) {
    const button = e.target instanceof Element && e.target.closest(".palette button");
    if (!button) return;
    const r = button.getBoundingClientRect();
    origin = { x: r.left + r.width / 2, y: r.top + r.height / 2 };
  }
  onDestroy(() => stopMotion?.());

  // Keep the existing illustration through every intermediate row count.
  // Decode the replacement before starting either animation.
  $effect(() => {
    const art = draw,
      accent = prefs.accent,
      night = dark,
      key = accent + night;
    if (!art || !width || !sceneHeight) return;
    const old = untrack(() => current);
    const recolor = !!old && old.key !== key;
    const motion = !reduced.current;
    const compact = small.current;
    const height = tileHeight,
      texture = textureHeight;
    if (
      !recolor &&
      old &&
      (zoom !== undefined || preview || (height === old.height && texture === old.texture && compact === old.compact))
    )
      return;
    let stale = false;
    async function render() {
      const image = art!.background(accent, night, texture);
      const img = new Image();
      img.src = image.slice(5, -2);
      try {
        await img.decode();
      } catch {
        /* The CSS renderer can still load the SVG. */
      }
      if (stale) return;
      stopMotion?.();
      previous = motion ? old : undefined;
      current = { key, image, height, texture, compact };
      if (!previous) return;
      await tick();
      if (!scene || !board || !burst || current.image !== image) return;
      const source = origin ?? { x: innerWidth * 0.8, y: 60 };
      const cancel = recolor
        ? spread(scene, board, burst, source, art!.motif(accent, night), small.current, ++serial)
        : undefined;
      const timer = setTimeout(
        () => {
          cancel?.();
          previous = undefined;
          stopMotion = undefined;
        },
        recolor ? 1500 : 440,
      );
      stopMotion = () => {
        clearTimeout(timer);
        cancel?.();
      };
    }
    const timer = setTimeout(() => void render(), old && !recolor && motion ? 190 : 0);
    return () => {
      stale = true;
      clearTimeout(timer);
    };
  });
</script>

<svelte:window onkeydown={keys} onclick={blank} onclickcapture={remember} />
<main
  class="shelf"
  inert={paused}
  bind:this={scroller}
  onscroll={scroll}
  onwheel={userScroll}
  ontouchstart={touch}
  ontouchmove={userScroll}
  ontouchend={touch}
  ontouchcancel={touch}
  use:gridZoom={{ enabled: prefs.pinchZoom, onpinch: pinch, onend: finishPinch }}
>
  <div class="sheet" bind:clientHeight={sceneHeight}>
    <div class="scene" aria-hidden="true" bind:this={scene}>
      {#if previous}
        <div
          class="under"
          style:background-image={previous.image}
          style:background-size={"100% " + previous.height + "px"}
        ></div>
        {#if previous.key !== current?.key}<div class="rim"></div>{/if}
      {/if}
      {#if current}
        {#key current}
          <div
            class="drawing"
            class:blend={previous?.key === current.key}
            style:background-image={current.image}
            style:background-size={"100% " + current.height + "px"}
          ></div>
        {/key}
      {/if}
      {#if cats.length}
        <div class="cats">
          {#each cats as cat}<i style={cat.s}></i>{/each}
        </div>
      {/if}
    </div>
    {#if !items.length}<p>{t("没有匹配的游戏")}</p>{/if}
    <div
      class="grid stickers"
      data-stickers
      bind:clientWidth={width}
      bind:this={board}
      style:height={layout.height + "px"}
      use:fadeOnFilter={filter}
      use:cardDrag={{
        scroller,
        movable: !query.trim(),
        selected: selected?.id ?? null,
        onpreview: (ids) => (preview = ids),
        onmove: move,
        onhold: (id) => {
          const g = library.get(id);
          if (g) more(g);
        },
      }}
    >
      {#each items as game, i (game.id)}
        {@const p = layout.positions[i]!}
        {@const blocked = permissionBlocked(game)}
        {@const active = selected?.id === game.id}
        <button
          class="sticker card"
          class:chosen={active}
          data-id={game.id}
          data-row={p.row}
          aria-pressed={active}
          aria-label={game.title}
          title={game.title}
          style:left={p.x + "px"}
          style:top={p.y + "px"}
          style:width={p.w + 2 * layout.border + "px"}
          style:height={p.h + 2 * layout.border + "px"}
          style:--tilt={p.tilt + "deg"}
          style:--z={1 + Math.floor(variation(game.id, 5) * 4)}
          style:--tag={`oklch(.44 .1 ${Math.floor(variation(game.id, 9) * 360)})`}
          onclick={() => select(game)}
          oncontextmenu={(e) => {
            e.preventDefault();
            more(game);
          }}
          ondblclick={() => {
            if (!blocked && !game.offline) nav.go({ name: "launch", gameId: game.id });
          }}
        >
          <!-- Keep the layout animation independent of the paper's rotation. -->
          <span class="mount"
            ><span class="paper">
              <Cover {game} measure={ratio} />
              {#if !game.coverUrl}<span class="fallback">{game.title}</span>{/if}
              {#if game.offline || blocked}<span class="badge"
                  >{blocked ? t("无权限") : game.offline === "disk" ? t("未连接") : t("找不到")}</span
                >{/if}
              {#if captions}
                <span class="caption" class:left={prefs.cardText === "left"} lang="ja">{game.title}</span>
              {/if}
              {#if snow && draw}<span class="cap" style:background-image={draw.cap(game.id, p.w + layout.border * 2, 5)}
                ></span>{/if}
            </span></span
          >
        </button>
      {/each}
    </div>
  </div>
</main>
<div class="burst" bind:this={burst} aria-hidden="true"></div>
{#if snow && draw && !reduced.current}
  {#each layers as [id, count, min, max, alpha, time, sway]}
    <div
      aria-hidden="true"
      class="snow"
      style:background-image={draw.flakes(id, count, min, max, alpha)}
      style:animation-duration={time + "s," + sway + "s,.7s"}
      style:--distance={small.current ? "420px" : "640px"}
    ></div>
  {/each}
{/if}
<div class="player-host" inert={paused || !selected || parked}>
  {#if selected && !parked}
    {@const game = selected}
    {@const ratio = ratios.get(game.coverUrl ?? "") ?? 5 / 7}
    <div
      class="player"
      class:tidy
      style:--flower={flower}
      transition:fly={{ duration: reduced.current ? 0 : 270, y: 155 }}
    >
      {#if snow && draw}<span class="cap" style:background-image={draw.cap("bar", Math.max(width, 240), 6)}
        ></span>{/if}
      <button
        class="summary"
        onclick={inspect}
        aria-label={t("游戏详情")}
        style:--peek-width={Math.sqrt((small.current ? 7200 : 19500) * ratio) + "px"}
      >
        {#key game.id}
          <Cover {game} hero />
          <span class="info"
            ><b lang="ja">{game.title}</b>
            <small>
              {#if small.current}
                {lastPlayedLabel(game.lastPlayed, library.now)}
              {:else}
                {bylineLabel(game.brand, game.year)} · {lastPlayedLabel(game.lastPlayed, library.now)} · {playTimeLabel(
                  game.playMinutes,
                )}
              {/if}
            </small>
          </span>
        {/key}
      </button>
      <GameActions {game} variant="collage">
        <button class="ghost" aria-label={t("更多操作")} onclick={() => more(game)}><Icon name="more" /></button>
      </GameActions>
    </div>
  {/if}
</div>

<style>
  .player-host {
    display: contents;
  }
  .shelf {
    position: relative;
    isolation: isolate;
    overflow: auto;
    overflow-x: hidden;
    flex: 1;
    min-height: 0;
    margin-top: calc(-1 * var(--head-size));
    --top: calc(32px + var(--head-size));
    --bottom: calc(var(--safe-bottom) + 190px);
    overscroll-behavior: none;
    scroll-padding-block: calc(38px + var(--head-size)) 180px;
    scrollbar-width: none;
    overflow-anchor: none;
  }
  /* Translated stickers must not extend the scroll range past the illustration. */
  .sheet {
    position: relative;
    box-sizing: border-box;
    min-height: 100%;
    padding: var(--top) max(var(--safe-right), var(--edge)) var(--bottom) max(var(--safe-left), var(--edge));
    overflow: clip;
  }
  .scene,
  .under,
  .rim,
  .drawing,
  .burst {
    position: absolute;
    inset: 0;
    pointer-events: none;
  }
  .scene {
    z-index: -2;
    overflow: hidden;
  }
  .under,
  .drawing {
    background-repeat: repeat-y;
    background-position: inherit;
  }
  .rim {
    background: var(--frame);
  }
  .burst {
    z-index: 14;
    overflow: hidden;
  }
  @media (prefers-reduced-motion: no-preference) {
    .blend {
      animation: develop 0.42s ease-in-out;
    }
    .cats i {
      transition:
        top 0.32s ease-out,
        left 0.32s ease-out;
    }
  }
  @keyframes develop {
    from {
      opacity: 0;
    }
    to {
      opacity: 1;
    }
  }
  .cats {
    position: absolute;
    top: var(--top);
    left: max(var(--safe-left), var(--edge));
    pointer-events: none;
  }
  .stickers {
    position: relative;
    --bd: 6px;
    --corner: 19px;
    --ring-size: 5px;
  }
  .sticker {
    all: unset;
    position: absolute;
    z-index: var(--z);
    cursor: pointer;
    user-select: none;
    -webkit-touch-callout: none;
  }
  .sticker.chosen,
  .sticker:focus-visible,
  .sticker:hover {
    z-index: 7;
  }
  .sticker:global(.dragging),
  .sticker:global(.lifted),
  .sticker:global(.settling) {
    z-index: 9;
  }
  .mount,
  .paper {
    position: absolute;
    inset: 0;
    display: block;
  }
  .paper {
    border-radius: var(--corner);
    background: var(--frame);
    padding: var(--bd);
    transform: rotate(var(--tilt));
    box-shadow:
      0 3px 3px #17264628,
      0 9px 15px -5px #1e213950;
    transition:
      transform 0.3s cubic-bezier(0.2, 1.9, 0.4, 1),
      box-shadow 0.2s;
  }
  .paper :global(.cv.tile) {
    height: 100%;
    border-radius: calc(var(--corner) - var(--bd));
    box-shadow: none;
  }
  .paper :global(img) {
    object-fit: contain;
  }
  .paper :global(.art) {
    background: var(--frame);
  }
  @media (hover: hover) {
    .sticker:hover .paper {
      transform: rotate(var(--tilt)) translateY(-5px) scale(1.03);
    }
  }
  .sticker.chosen .paper,
  .sticker:focus-visible .paper,
  .sticker:global(.dragging) .paper,
  .sticker:global(.lifted) .paper {
    transform: scale(var(--lift, 1.08));
    box-shadow:
      0 0 0 var(--ring-size) var(--ring),
      0 14px 24px #13204542;
  }
  .caption,
  .badge {
    position: absolute;
    top: calc(100% - 3px);
    left: 50%;
    translate: -50%;
    max-width: 92%;
    box-sizing: border-box;
    background: var(--tag);
    color: white;
    font-size: 13px;
    line-height: 26px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    padding: 0 10px;
    border-radius: 0 0 9px 9px;
    box-shadow: 0 3px 5px #19233420;
  }
  .left {
    left: 8%;
    translate: none;
    max-width: 85%;
  }
  .badge {
    top: auto;
    bottom: 8px;
    border-radius: 12px;
    background: #192134df;
    font-size: 11px;
  }
  .fallback {
    position: absolute;
    inset: 10%;
    display: grid;
    place-items: center;
    color: #212535;
    overflow: hidden;
    overflow-wrap: anywhere;
  }
  .chosen .caption {
    background: var(--bar);
    color: var(--on-bar);
  }
  .cap {
    position: absolute;
    top: -10px;
    left: 0;
    right: 0;
    height: 21px;
    background-size: 100% 100%;
    pointer-events: none;
  }
  .snow {
    position: absolute;
    inset: calc(-1 * var(--distance)) -20px 0;
    pointer-events: none;
    z-index: 4;
    background-size: var(--distance);
    animation:
      fall linear infinite,
      sway ease-in-out alternate infinite,
      develop ease both;
  }
  @keyframes fall {
    to {
      transform: translateY(var(--distance));
    }
  }
  @keyframes sway {
    from {
      translate: -13px 0;
    }
    to {
      translate: 13px 0;
    }
  }
  p {
    text-align: center;
    color: var(--surface-fg);
  }
  .player {
    position: absolute;
    bottom: calc(var(--safe-bottom) + 24px);
    left: max(var(--edge), var(--safe-left));
    right: max(var(--edge), var(--safe-right));
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 14px;
    z-index: 6;
    height: 104px;
    box-sizing: border-box;
    background: var(--bar);
    color: var(--on-bar);
    padding: 0 24px 0 34px;
    border-radius: 34px;
    box-shadow:
      0 0 0 6px var(--frame),
      0 16px 32px -9px #1b214c77;
  }
  .summary {
    all: unset;
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 20px;
    cursor: pointer;
  }
  .summary:focus-visible {
    outline: 2px solid currentColor;
  }
  .summary :global(.cv.hero) {
    /* Bound only the width so the cover's own aspect ratio always determines its height. */
    box-sizing: content-box;
    width: min(44%, var(--peek-width), calc(132px * var(--ratio)));
    height: auto;
    translate: 0 min(0px, 41px - 50%);
    transform: rotate(-4deg);
    border: 5px solid var(--frame);
  }
  .info {
    min-width: 0;
    display: grid;
    gap: 6px;
  }
  b,
  small {
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  b {
    font-size: 24px;
  }
  small {
    font-size: 14px;
  }
  .player :global(.game-actions.collage) {
    container-type: normal;
    margin: 0;
    flex: none;
    gap: 12px;
  }
  .player :global(.collage > button) {
    width: 54px;
    height: 54px;
    background: var(--frame);
    color: var(--bar);
    border-radius: 99px;
  }
  .player :global(.collage .primary) {
    flex: none;
    order: 5;
    width: 136px;
    height: 136px;
    padding: 0;
    gap: 3px;
    font-weight: 800;
    background: #fff;
    clip-path: var(--flower);
    display: flex;
    flex-direction: column;
    font-size: 16px;
    translate: 0 -9px;
    color: var(--bar);
  }
  /* Keep labels inside the narrowest part of the scalloped launch button. */
  .player :global(.primary span) {
    max-width: 90px;
    white-space: normal;
    overflow-wrap: anywhere;
    display: -webkit-box;
    -webkit-box-orient: vertical;
    line-clamp: 2;
    -webkit-line-clamp: 2;
    line-height: 1.2;
  }
  .player :global(.primary span:not(:lang(zh))) {
    font-size: 15px;
  }
  .player :global(.primary svg) {
    width: 32px;
    height: 32px;
  }
  .player :global(.fav.on) {
    background: var(--bar);
    box-shadow: inset 0 0 0 3px var(--frame);
    color: white;
  }
  .player :global(button:focus-visible) {
    outline: 3px solid var(--on-bar);
  }
  @media (max-width: 700px), (max-height: 510px) {
    .shelf {
      --top: calc(20px + var(--head-size));
      --bottom: calc(var(--safe-bottom) + 140px);
      scroll-padding-block: calc(25px + var(--head-size)) 126px;
    }
    .stickers {
      --lift: 1.07;
      --bd: 4px;
      --corner: 14px;
      --ring-size: 3.5px;
    }
    .player {
      height: 82px;
      gap: 6px;
      padding: 0 5px 0 12px;
      bottom: calc(var(--safe-bottom) + 12px);
      border-radius: 26px;
      box-shadow:
        0 0 0 4px var(--frame),
        0 8px 24px #11163c44;
    }
    .summary {
      gap: 10px;
    }
    .summary :global(.cv.hero) {
      width: min(44%, var(--peek-width), calc(96px * var(--ratio)));
      translate: 0 min(0px, 33px - 50%);
      border-width: 3px;
    }
    .player :global(.game-actions.collage) {
      gap: 3px;
    }
    .player :global(.collage .fav),
    .player :global(.collage .settings) {
      display: none;
    }
    .player :global(.collage .ghost) {
      width: 38px;
      height: 38px;
    }
    .player :global(.collage .primary) {
      width: clamp(76px, 22vw, 92px);
      height: clamp(76px, 22vw, 92px);
      translate: 0;
    }
    .player :global(.primary span) {
      position: absolute;
      width: 1px;
      height: 1px;
      overflow: hidden;
      clip-path: inset(100%);
    }
    b {
      font-size: 15px;
      white-space: normal;
      overflow-wrap: anywhere;
      display: -webkit-box;
      line-clamp: 2;
      -webkit-line-clamp: 2;
      -webkit-box-orient: vertical;
    }
    small {
      font-size: 11px;
    }
  }
  .tidy .summary :global(.cv.hero) {
    transform: none;
  }
  .player :global(.primary[aria-disabled="true"]),
  .player :global(.primary:disabled) {
    opacity: 0.63;
    filter: grayscale(0.6);
  }
  .player :global(.primary:focus-visible) {
    background: var(--bar);
    color: white;
    outline: none;
  }
  @media (prefers-reduced-motion: no-preference) {
    .player {
      transition:
        background-color 0.36s ease 0.26s,
        box-shadow 0.36s ease 0.26s;
    }
    .player :global(.collage > button) {
      transition:
        transform 0.3s cubic-bezier(0.2, 1.9, 0.4, 1),
        color 0.36s ease 0.26s,
        background-color 0.36s ease 0.26s;
    }
    .player :global(.collage .primary:focus-visible) {
      transform: rotate(12deg) scale(1.05);
    }
    .summary :global(.cv.hero) {
      animation: stick 0.46s cubic-bezier(0.2, 1.5, 0.4, 1);
    }
    .info {
      animation: caption-in 0.26s ease-out;
    }
    .cap {
      animation: develop 0.65s ease-out;
    }
    .paper {
      transition:
        transform 0.36s cubic-bezier(0.2, 1.9, 0.4, 1),
        box-shadow 0.22s,
        background-color 0.38s;
    }
    @media (hover: hover) {
      .player :global(.collage .primary:not(:disabled, [aria-disabled="true"]):hover) {
        transform: rotate(12deg) scale(1.05);
      }
      .player :global(.collage .ghost:hover) {
        transform: translateY(-2px);
      }
    }
    .player :global(.collage .primary:not(:disabled, [aria-disabled="true"]):active) {
      transform: rotate(-6deg) scale(0.92);
      opacity: 1;
      transition-duration: 80ms;
    }
  }
  @keyframes stick {
    from {
      transform: translateY(-60px) rotate(12deg) scale(1.25);
      opacity: 0;
    }
  }
  @keyframes caption-in {
    from {
      transform: translateY(8px);
      opacity: 0;
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .paper,
    .player :global(button),
    .summary :global(.cv.hero) {
      transition: none;
    }
  }
</style>
