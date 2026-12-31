<script module lang="ts">
  const flower =
    "polygon(" +
    Array.from({ length: 144 }, (_, i) => {
      const a = (Math.PI * i) / 72,
        r = 46 + 3.8 * Math.cos(a * 12);
      return `${50 + r * Math.cos(a)}% ${50 + r * Math.sin(a)}%`;
    }).join(",") +
    ")";
  /** The shapes of the covers, kept so that the shelf comes back as it was. */
  const ratios = new SvelteMap<string, number>();
</script>

<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { libraryShortcutsBlocked } from "../lib/dialog-focus";
  import { flushSync, onDestroy, onMount, tick, untrack } from "svelte";
  import { MediaQuery, SvelteMap } from "svelte/reactivity";
  import { fade, fly } from "svelte/transition";
  import "../collage.css";
  import { ACCENTS } from "../lib/settings-form.svelte";
  import { permissionBlocked } from "../lib/android-access.svelte";
  import { adjacentCard, cardDrag } from "../lib/card-drag";
  import { CollagePinch, spread, settleZoom, type CurtainSnapshot } from "../lib/collage-motion";
  import {
    COLLAGE_GEARS,
    collageGearIndex,
    paperOffset,
    snapCollageScale,
    stickers,
    stickerTraits,
    variation,
  } from "../lib/collage";
  import { gridZoom } from "../lib/grid-zoom";
  import { hapticTick } from "../lib/host";
  import { t } from "../lib/i18n.svelte";
  import { lastGame, showLastGame } from "../lib/last-game.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { prefs, savePrefs, type Accent } from "../lib/prefs.svelte";
  import { theme } from "../lib/theme.svelte";
  import { bylineLabel, lastPlayedLabel, playTimeLabel } from "../lib/format";
  import { fadeOnFilter } from "../lib/reflow";
  import type { Game, LibraryFilter } from "../lib/types";
  import { motionMs, reduced } from "../lib/reduced-motion";
  import { textLang } from "../lib/text-lang";
  import { withBadges } from "../lib/cover-badge-text";
  import Cover from "./Cover.svelte";
  import CoverBadges from "./CoverBadges.svelte";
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
    palette,
    query,
    filter,
    preview = $bindable(),
    onoverlap,
  }: {
    items: Game[];
    selected: Game | undefined;
    pick: (game: Game) => void;
    more: (game: Game) => void;
    clear: () => void;
    inspect: () => void;
    paused: boolean;
    palette: boolean;
    query: string;
    filter: LibraryFilter;
    preview: string[] | null;
    onoverlap?: (value: number) => void;
  } = $props();
  const small = new MediaQuery("(max-width: 700px), (max-height: 510px)");
  const dark = $derived(theme.dark);
  const snow = $derived(prefs.accent === "blue" && dark);
  let board = $state<HTMLElement>();
  let scroller = $state<HTMLElement>();
  let available = $state(0),
    width = $state(0),
    shelfWidth = $state(0),
    shelfHeight = $state(0);
  let activePinch: CollagePinch | null = null;
  let pinching = $state(false);
  let ratioFrame = 0;
  let overlapFrame = 0;
  let lastOverlap = -1;
  const pendingRatios = new Map<string, number>();
  onDestroy(() => {
    activePinch?.cancel();
    activePinch = null;
    cancelAnimationFrame(ratioFrame);
    cancelAnimationFrame(overlapFrame);
    pendingRatios.clear();
    onoverlap?.(0);
  });
  // Pinches anchor at the fingers. Toolbar and keyboard changes keep the
  // first visible sticker in view while the shelf rearranges around it.
  let scale = $state(snapCollageScale(prefs.stickerScale));
  let tidy = $state(prefs.tidyCollage);
  $effect(() => {
    const nextScale = snapCollageScale(prefs.stickerScale),
      nextTidy = prefs.tidyCollage;
    if (nextScale === untrack(() => scale) && nextTidy === untrack(() => tidy)) return;
    untrack(() => {
      activePinch?.cancel();
      activePinch = null;
      pinching = false;
      flushRatios();
      void arrange(() => {
        scale = nextScale;
        tidy = nextTidy;
      });
    });
  });
  let art = $state.raw<typeof import("../lib/collage-art.js")>();
  onMount(() => {
    void import("../lib/collage-art.js").then((module) => (art = module));
    // Going back to its place is no browsing: the player stays.
    if (selected) reveal();
    showLastGame(scroller);
  });
  let compactLayout = $state(untrack(() => small.current));
  // Instantiate only the active breakpoint's illustration cache so mobile and
  // desktop SVG caches are never retained simultaneously.
  const draw = $derived(art?.illustrations(compactLayout));
  $effect(() => {
    const active = draw;
    return () => active?.clear();
  });
  export function scenePreview(accent: Accent) {
    return draw?.preview(accent, dark);
  }

  // Resize the composed shelf with the window. Only repack the rows after
  // the drag stops, so a sticker never teleports across a row boundary.
  let fitting = $state(false);
  let windowHeight = $state(0);
  let pivot = $state(0);
  let inset = $state(0);
  let paperWidth = $state(0);
  let paperScale = $state(1);
  const fit = $derived(fitting && width ? available / width : 1);
  $effect(() => {
    const target = available, compact = small.current, instant = reduced.current;
    const grid = board, shelf = scroller;
    const busy = pinching || !!preview;
    // Keep resetting the timer during a height-only drag past the short
    // window breakpoint, even when the grid width stays constant.
    if (!grid || !shelf || !target || !windowHeight || busy) return;
    return untrack(() => {
      function apply() {
        fitting = false;
        paperScale = 1;
        paperWidth = shelf!.clientWidth;
        width = target;
        compactLayout = compact;
      }
      if (!width || instant || !items.length ||
          (target === width && compactLayout === compact)) {
        apply();
        return;
      }
      if (!fitting) {
        // A toolbar wrap changes the top padding mid-drag. Include that
        // displacement in the final reflow instead of jumping a whole row.
        inset = grid.offsetTop;
        pivot = Math.max(0, shelf.scrollTop - inset);
      }
      fitting = true;
      paperScale = paperWidth ? shelf.clientWidth / paperWidth : 1;
      // A resize may already be queued when a busy frame releases the
      // timer. Let the next layout report its width before committing.
      let pending = 0;
      const timer = setTimeout(() => {
        pending = requestAnimationFrame(() => {
          if (grid.parentElement?.clientWidth === target) void settleSize();
        });
      }, 155);
      const settleSize = async () => {
        const before = layout, rect = grid.getBoundingClientRect(), shown = fit;
        const scroll = shelf.scrollTop;
        const point = { x: rect.left + 1, y: rect.top + pivot * shown };
        apply();
        await tick();
        if (grid === board && !pinching && !preview && before.positions.length === layout.positions.length) {
          settleZoom(grid, shelf, before, layout, point, rect, shown, reduced.current, true);
          holdPaper(shelf.scrollTop - scroll);
        }
      };
      return () => {
        clearTimeout(timer);
        cancelAnimationFrame(pending);
      };
    });
  });

  let lastCount = untrack(() => items.length);
  $effect(() => {
    const count = items.length;
    if (count !== lastCount || preview) {
      lastCount = count;
      if (activePinch) {
        activePinch.cancel();
        activePinch = null;
        pinching = false;
        flushRatios();
      }
    }
  });

  const captions = $derived(!compactLayout && prefs.cardText !== "hidden");
  const shapes = $derived(items.map((g) => stickerTraits(g.id)));
  const tiles = $derived(items.map((g, i) => ({
    id: g.id, traits: shapes[i]!, ratio: ratios.get(g.coverUrl ?? g.immersiveUrl ?? "") ?? 5 / 7,
  })));
  const layout = $derived(
    stickers(
      tiles,
      Math.max(width, 220),
      compactLayout,
      tidy,
      prefs.librarySort === "recent" && !query,
      captions,
      scale,
    ),
  );
  // Seamless periodic motif tiles keep a fixed 1:1 aspect ratio at any shelf
  // length, so zooming or adding games never regenerates or re-decodes SVGs.
  const textureHeight = $derived(compactLayout ? 1170 : 1440);
  const paperSpan = $derived(fitting && paperWidth ? paperWidth : Math.max(shelfWidth, width, 240));
  const tileHeight = $derived(
    Math.max(1, Math.round(paperSpan * (compactLayout ? 1170 / 390 : 1440 / 1280))),
  );
  let lastCats: { s: string }[] = [];
  const cats = $derived.by(() => {
    if (prefs.accent !== "graphite" || !draw || !width) return (lastCats = []);
    if (preview || pinching) return lastCats;
    const group = items.slice(0, 100);
    const positions = Object.fromEntries(group.map((g, i) => [g.id, layout.positions[i]!]));
    return (lastCats = draw.cats(group, positions, layout.border, dark));
  });
  const layers = $derived([
    ["far", compactLayout ? 26 : 46, 0.8, 1.9, 0.7, 34, 11],
    ["mid", compactLayout ? 13 : 20, 1.8, compactLayout ? 3.1 : 3.8, 0.92, 21, 8],
    ["near", compactLayout ? 4 : 6, 3.6, compactLayout ? 4.6 : 6, 1, 13, 6],
  ] as const);
  function flushRatios() {
    if (ratioFrame) cancelAnimationFrame(ratioFrame);
    ratioFrame = 0;
    if (activePinch || !pendingRatios.size) return;
    for (const [url, value] of pendingRatios) {
      if (ratios.get(url) !== value) ratios.set(url, value);
    }
    pendingRatios.clear();
    if (ratios.size > items.length + 32) {
      const live = new Set(items.map((g) => g.coverUrl ?? g.immersiveUrl).filter((u): u is string => !!u));
      for (const url of ratios.keys()) {
        if (!live.has(url)) ratios.delete(url);
      }
    }
  }
  function ratio(url: string, value: number) {
    if (!(value > 0) || ratios.get(url) === value) return;
    pendingRatios.set(url, value);
    if (!activePinch && !ratioFrame) ratioFrame = requestAnimationFrame(flushRatios);
  }
  // Scrolling only parks the player. A cleared selection must never be
  // reconstructed by a delayed scroll event.
  let moving = $state(false);
  let touching = $state(false);
  let revealing = false;
  let idle: ReturnType<typeof setTimeout> | undefined;
  const parked = $derived(moving || !!preview || pinching);
  function settle() {
    clearTimeout(idle);
    if (touching && moving) return;
    idle = setTimeout(() => {
      moving = false;
      revealing = false;
    }, 420);
  }
  function reportOverlap() {
    overlapFrame = 0;
    if (!scroller || !onoverlap) return;
    const progress = Math.min(1, Math.max(0, scroller.scrollTop / (small.current ? 32 : 48)));
    const eased = progress * progress * (3 - 2 * progress);
    if (eased === lastOverlap) return;
    lastOverlap = eased;
    onoverlap(eased);
  }
  function scroll() {
    if (onoverlap && !overlapFrame) overlapFrame = requestAnimationFrame(reportOverlap);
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
      libraryShortcutsBlocked()
    )
      return;
    if (e.key.startsWith("Arrow")) {
      const focus = document.activeElement?.closest<HTMLElement>("[data-id]")?.dataset.id;
      const start = items.findIndex((item) => item.id === (focus ?? selected?.id ?? lastGame.id));
      const index = start < 0 ? 0 : adjacentCard(board, start, e.key);
      const card = board.children[index] as HTMLElement | undefined;
      if (!card) return;
      e.preventDefault();
      reveal();
      card.focus();
      pick(items[index]!);
    } else if (
      device.canLaunch && e.key === "Enter" &&
      selected &&
      !e.repeat &&
      (document.activeElement === document.body || document.activeElement?.closest(".sticker.chosen"))
    ) {
      e.preventDefault();
      document.querySelector<HTMLButtonElement>(".player .primary")?.click();
    }
  }
  function blank(e: MouseEvent) {
    if (paused) return;
    const slot = board?.parentElement;
    const flow = slot?.parentElement;
    if (e.target === board || e.target === slot || e.target === flow || e.target === flow?.parentElement || e.target === scroller) clear();
  }
  function move(ids: string[], id: string) {
    library.move(ids, id);
    const game = library.get(id);
    if (game) pick(game);
  }
  async function arrange(apply: () => void, at?: { x: number; y: number }) {
    if (!board || !scroller || !items.length) {
      apply();
      return;
    }
    const grid = board,
      shelf = scroller,
      before = layout,
      rect = grid.getBoundingClientRect(),
      scroll = shelf.scrollTop,
      insetTop = parseFloat(getComputedStyle(shelf).scrollPaddingTop) || 0,
      shelfRect = shelf.getBoundingClientRect(),
      point = at ?? { x: rect.left + 1, y: Math.max(rect.top + 1, shelfRect.top + insetTop + 1) };
    apply();
    await tick();
    if (grid === board && !pinching && !preview && before.positions.length === layout.positions.length) {
      settleZoom(grid, shelf, before, layout, point, rect, 1, reduced.current);
      holdPaper(shelf.scrollTop - scroll);
    }
  }

  function buildGearLayout(gear: number) {
    return stickers(
      tiles,
      Math.max(width, 220),
      compactLayout,
      tidy,
      prefs.librarySort === "recent" && !query,
      captions,
      COLLAGE_GEARS[gear]!,
    );
  }

  function pinch(multiplier: number, at: { x: number; y: number }) {
    if (fitting || !board || !scroller || !items.length || !(multiplier > 0) || !Number.isFinite(multiplier)) return;
    if (!activePinch) {
      const currentGear = collageGearIndex(scale);
      pinching = true;
      activePinch = new CollagePinch(
        board,
        scroller,
        currentGear,
        layout,
        Math.max(width, 220),
        reduced.current,
        buildGearLayout,
        (gear, finalScroll, clearTransforms, anchor) => {
          activePinch = null;
          pinching = false;
          const next = COLLAGE_GEARS[gear]!;
          const beforeScroll = scroller?.scrollTop ?? 0;
          clearTransforms();
          flushRatios();
          if (scale !== next) {
            scale = prefs.stickerScale = next;
            savePrefs();
          }
          flushSync();
          if (scroller) {
            // Rows may have repacked when buffered covers finished decoding.
            const p = layout.positions[anchor.index]!;
            scroller.scrollTop = finalScroll + p.y + anchor.along * (p.h + 2 * layout.border) - anchor.y;
            holdPaper(scroller.scrollTop - beforeScroll);
            flushSync();
          }
        },
        hapticTick,
      );
    }
    activePinch.pull(multiplier, at);
  }

  function finishPinch() {
    activePinch?.release();
  }

  // Only compensate automatic scroll corrections, never a user scroll.
  let correction = $state(0);
  function holdPaper(delta: number) {
    if (delta && !reduced.current) correction += delta;
  }

  type PaperEntry = { url: string; img: HTMLImageElement; ready: Promise<void> };
  type GroundEntry = { url: string; img: HTMLImageElement; ratio: number; ready: Promise<void> };
  type ActiveScene = {
    key: string;
    compact: boolean;
    paperUrl: string;
    paperImg: HTMLImageElement;
    sky: readonly [string, string];
    ground: GroundEntry | null;
  };
  let activeScene = $state.raw<ActiveScene>();
  let curtain = $state<HTMLCanvasElement>();
  let burst = $state<HTMLElement>();
  let origin: { x: number; y: number } | undefined;
  let serial = 0;
  let waveMotion: { isWaveActive: () => boolean; clear: (releaseBuffer?: boolean) => void } | undefined;
  function remember(e: MouseEvent) {
    const button = e.target instanceof Element && e.target.closest(".palette button");
    if (!button) return;
    const r = button.getBoundingClientRect();
    origin =
      e.detail > 0 && e.clientX >= r.left && e.clientX <= r.right && e.clientY >= r.top && e.clientY <= r.bottom
        ? { x: e.clientX, y: e.clientY }
        : { x: r.left + r.width / 2, y: r.top + r.height / 2 };
  }
  onDestroy(() => waveMotion?.clear());

  // Reuse the exact periodic SVG across recolors and zooms while keeping
  // peak decoded bitmap memory tightly bounded.
  const papers = new Map<string, PaperEntry>();
  const grounds = new Map<string, GroundEntry>();
  function paperKey(accent: Accent, night: boolean, compact: boolean, texture: number) {
    return `${accent}-${night}-${compact}-${texture}`;
  }
  function trimPapers(limit: number) {
    if (papers.size <= limit) return;
    for (const [id, candidate] of papers) {
      if (papers.size <= limit) break;
      if (activeScene?.paperUrl === candidate.url) continue;
      URL.revokeObjectURL(candidate.url);
      candidate.img.src = "";
      papers.delete(id);
    }
  }
  function paper(art: NonNullable<typeof draw>, accent: Accent, night: boolean, compact: boolean, texture: number) {
    const key = paperKey(accent, night, compact, texture);
    const cached = papers.get(key);
    if (cached) {
      papers.delete(key);
      papers.set(key, cached);
      return cached;
    }
    const svg = art.background(accent, night, texture, true);
    const url = URL.createObjectURL(new Blob([svg], { type: "image/svg+xml" }));
    const img = new Image();
    img.src = url;
    const ready = img.decode().catch(() => {});
    const entry = { url, img, ready };
    papers.set(key, entry);
    trimPapers(compact ? 2 : 3);
    return entry;
  }
  function groundLayer(art: NonNullable<typeof draw>, accent: Accent, night: boolean, compact: boolean): GroundEntry | null {
    const spec = art.ground(accent, night, true);
    if (!spec) return null;
    const key = `${accent}-${night}-${compact}`;
    const cached = grounds.get(key);
    if (cached) return cached;
    const url = URL.createObjectURL(new Blob([spec.svg], { type: "image/svg+xml" }));
    const img = new Image();
    img.src = url;
    const ready = img.decode().catch(() => {});
    const entry = { url, img, ratio: spec.ratio, ready };
    grounds.set(key, entry);
    return entry;
  }
  $effect(() => {
    const onHide = () => {
      if (document.hidden) trimPapers(1);
    };
    document.addEventListener("visibilitychange", onHide);
    return () => document.removeEventListener("visibilitychange", onHide);
  });
  onDestroy(() => {
    for (const { url, img } of papers.values()) {
      URL.revokeObjectURL(url);
      img.src = "";
    }
    papers.clear();
    for (const { url, img } of grounds.values()) {
      URL.revokeObjectURL(url);
      img.src = "";
    }
    grounds.clear();
  });

  // Warm at most 1–2 nearby illustrations while the palette is open.
  $effect(() => {
    const art = draw;
    if (!art || !palette || fitting || pinching || preview || !width) return;
    const compact = compactLayout, night = dark, texture = textureHeight, active = prefs.accent;
    const activeIdx = ACCENTS.findIndex((a) => a.value === active);
    const ordered = activeIdx >= 0
      ? [...ACCENTS.slice(activeIdx + 1), ...ACCENTS.slice(0, activeIdx)]
      : ACCENTS;
    const pending = ordered
      .filter((a) => a.value !== active && !papers.has(paperKey(a.value, night, compact, texture)))
      .slice(0, compact ? 1 : 2);
    let stopped = false;
    let timer: ReturnType<typeof setTimeout>;
    let idle: number | undefined;
    function schedule() {
      if (!pending.length || stopped) return;
      if (typeof requestIdleCallback === "function") idle = requestIdleCallback(warm);
      else timer = setTimeout(warm, 100);
    }
    function warm() {
      const next = pending.shift();
      if (!next || stopped) return;
      void paper(art!, next.value, night, compact, texture).ready.then(schedule);
    }
    timer = setTimeout(schedule, 300);
    return () => {
      stopped = true;
      clearTimeout(timer);
      if (idle !== undefined) cancelIdleCallback(idle);
    };
  });

  // Periodic motif tiles stay valid across every zoom gear and row count.
  // Only recolors or breakpoint changes swap the active illustration.
  $effect(() => {
    const art = draw,
      accent = prefs.accent,
      night = dark,
      compact = compactLayout,
      texture = textureHeight,
      key = `${accent}-${night}`;
    if (!art || !width || fitting) return;
    const prev = untrack(() => activeScene);
    if (prev && prev.key === key && prev.compact === compact) return;
    let stale = false;
    async function render() {
      const nextPaper = paper(art!, accent, night, compact, texture);
      const nextGround = groundLayer(art!, accent, night, compact);
      await Promise.all([nextPaper.ready, nextGround?.ready]);
      if (stale) return;
      const nextScene: ActiveScene = {
        key,
        compact,
        paperUrl: nextPaper.url,
        paperImg: nextPaper.img,
        sky: art!.sky(accent, night),
        ground: nextGround,
      };
      const currentScene = untrack(() => activeScene);
      const recolor = !!currentScene && currentScene.key !== key;
      if (!recolor || reduced.current || !currentScene || !curtain || !scroller || !board || !burst) {
        if (!recolor && waveMotion?.isWaveActive()) waveMotion.clear();
        activeScene = nextScene;
        origin = undefined;
        return;
      }
      const curHeight = untrack(() => tileHeight);
      const outgoing: CurtainSnapshot = {
        sky: currentScene.sky,
        paper: currentScene.paperImg,
        tileHeight: curHeight,
        offsetY: paperOffset(untrack(() => correction) - scroller.scrollTop, curHeight),
        ground: currentScene.ground ? { img: currentScene.ground.img, ratio: currentScene.ground.ratio } : null,
      };
      const interrupted = waveMotion?.isWaveActive() ?? false;
      waveMotion?.clear(false);
      let source = origin;
      origin = undefined;
      if (!source) {
        const btn = document.querySelector(".collage .tool[aria-expanded]");
        if (btn) {
          const r = btn.getBoundingClientRect();
          source = { x: r.left + r.width / 2, y: r.top + r.height / 2 };
        } else {
          source = { x: innerWidth * 0.8, y: 60 };
        }
      }
      const effects = spread(
        curtain,
        scroller,
        board,
        burst,
        outgoing,
        interrupted,
        art!.frameColor(accent, night),
        source,
        art!.motif(accent, night),
        compact,
        ++serial,
        untrack(() => layout),
      );
      activeScene = nextScene;
      const timer = setTimeout(() => effects.clear(), 1680);
      waveMotion = {
        isWaveActive: effects.isWaveActive,
        clear(releaseBuffer = true) {
          clearTimeout(timer);
          effects.clear(releaseBuffer);
        },
      };
    }
    if (papers.has(paperKey(accent, night, compact, texture))) untrack(() => void render());
    else void render();
    return () => {
      stale = true;
    };
  });
  const motifOffset = $derived(paperOffset(correction, tileHeight));
</script>

<svelte:window bind:innerHeight={windowHeight} onkeydown={keys} onclick={blank} onclickcapture={remember} />
<div
  class="sky"
  aria-hidden="true"
  style:background={activeScene ? `linear-gradient(180deg, ${activeScene.sky[0]}, ${activeScene.sky[1]})` : undefined}
></div>
<main
  class="shelf"
  inert={paused}
  bind:this={scroller}
  bind:clientWidth={shelfWidth}
  bind:clientHeight={shelfHeight}
  onscroll={scroll}
  onwheel={userScroll}
  ontouchstart={touch}
  ontouchmove={userScroll}
  ontouchend={touch}
  ontouchcancel={touch}
  use:gridZoom={{ enabled: prefs.pinchZoom, continuous: true, onpinch: pinch, onend: finishPinch }}
>
  <div class="viewport-overlay" aria-hidden="true" style:--shelf-height={shelfHeight + "px"}>
    {#if activeScene?.ground}
      <div
        class="ground"
        style:background-image={`url("${activeScene.ground.url}")`}
        style:aspect-ratio={String(activeScene.ground.ratio)}
      ></div>
    {/if}
    <canvas class="curtain" bind:this={curtain}></canvas>
  </div>
  <div class="sheet" style:--top={fitting ? inset + "px" : undefined}>
    {#if activeScene}
      <div
        class="motifs"
        class:fitting
        aria-hidden="true"
        style:width={fitting ? paperWidth + "px" : undefined}
        style:transform={fitting ? `scaleX(${paperScale})` : undefined}
        style:--paper={`url("${activeScene.paperUrl}")`}
        style:--tile-height={tileHeight + "px"}
        style:background-position-y={motifOffset ? motifOffset + "px" : undefined}
      ></div>
    {/if}
    {#if cats.length}
      <div class="cats" aria-hidden="true" in:fade={{ duration: motionMs(220) }} out:fade={{ duration: motionMs(260) }}>
        {#each cats as cat}<i style={cat.s}></i>{/each}
      </div>
    {/if}
    <div class="stickers-flow" use:fadeOnFilter={{ filter, axis: "x" }}>
      {#if !items.length}
        <div class="empty-collage">
          <p>{prefs.libraryPlayability === "playable" ? t("没有可玩的游戏") : prefs.libraryPlayability === "unplayable" ? t("所有游戏都可玩") : t("没有匹配的游戏")}</p>
          {#if prefs.libraryPlayability !== "all"}
            <div class="empty-acts">
              <button type="button" class="empty-btn" onclick={() => { prefs.libraryPlayability = "all"; savePrefs(); }}>
                {t("显示全部")}
              </button>
              <button type="button" class="empty-btn" disabled={library.refreshing} onclick={() => void library.refreshAvailability()}>
                {t("刷新状态")}
              </button>
            </div>
          {/if}
        </div>
      {/if}
      <!-- Keep the painted board at its packed size. Only the scroll extent
           and compositor transform follow intermediate window widths. -->
      <div bind:clientWidth={available} style:height={fitting ? pivot + (layout.height - pivot) * fit + "px" : undefined}>
        <div
          class="grid stickers"
          data-stickers
          onfocusin={(e) => {
            // Tabbing scrolls the shelf too, but it is not browsing.
            if (e.target instanceof Element && e.target.matches(":focus-visible")) reveal();
          }}
          class:zoomable={pinching || fitting}
          class:compact={compactLayout}
          style:width={fitting ? width + "px" : undefined}
          style:scale={fitting ? fit : undefined}
          style:transform-origin={fitting ? `0 ${pivot}px` : undefined}
          bind:this={board}
          style:height={layout.height + "px"}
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
          {@const offlineLabel = game.offline === "unlinked"
            ? `${game.title} · ${t("未在本机")}`
            : game.offline === "disk"
              ? `${game.title}，${t("磁盘未连接")}`
              : blocked
                ? `${game.title}，${t("需要文件访问权限")}`
                : game.offline
                  ? `${game.title}，${t("找不到文件夹")}`
                  : game.title}
          <button
            class="sticker card"
            class:chosen={active}
            data-id={game.id}
            data-row={p.row}
            aria-pressed={active}
            aria-label={withBadges(offlineLabel, game)}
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
              if (device.canLaunch && !blocked && !game.offline) nav.go({ name: "launch", gameId: game.id });
            }}
          >
            <!-- Keep the layout animation independent of the paper's rotation. -->
            <span class="mount"
              ><span class="paper">
                <Cover {game} measure={ratio} lazy={i >= 24} windowed {scroller}>
                  {#snippet children()}
                    <CoverBadges {game} small={compactLayout} bottom={!(game.offline === "unlinked" || (prefs.dimOfflineCards && (game.offline || blocked)))} />
                  {/snippet}
                </Cover>
                {#if !(game.coverUrl ?? game.immersiveUrl)}<span class="fallback">{game.title}</span>{/if}
                {#if game.offline === "unlinked" || (prefs.dimOfflineCards && (game.offline || blocked))}<span class="badge cover-tag"
                    >{game.offline === "unlinked" ? t("未在本机") : blocked ? t("无权限") : game.offline === "disk" ? t("未连接") : t("找不到")}</span
                  >{/if}
                {#if captions}
                  <span class="caption" class:left={prefs.cardText === "left"} lang={textLang(game.title)}>{game.title}</span>
                {/if}
                {#if snow && draw}<span class="cap" style:background-image={draw.cap(game.id, p.w + layout.border * 2, 5)}
                  ></span>{/if}
              </span></span
            >
          </button>
        {/each}
        </div>
      </div>
    </div>
  </div>
</main>
<div class="burst" bind:this={burst} aria-hidden="true"></div>
{#if snow && draw && !reduced.current}
  <div class="snowfall" class:paused out:fade={{ duration: motionMs(300) }}>
    {#each layers as [id, count, min, max, alpha, time, sway]}
      <div
        aria-hidden="true"
        class="snow"
        style:background-image={draw.flakes(id, count, min, max, alpha)}
        style:animation-duration={time + "s," + sway + "s,.7s"}
        style:--distance={compactLayout ? "420px" : "640px"}
      ></div>
    {/each}
  </div>
{/if}
<div class="player-host" inert={paused || !selected || parked}>
  {#if selected && !parked}
    {@const game = selected}
    {@const ratio = ratios.get(game.coverUrl ?? game.immersiveUrl ?? "") ?? 5 / 7}
    <div
      class="player"
      class:tidy
      style:--flower={flower}
      transition:fly={{ duration: motionMs(270), y: 155 }}
    >
      {#if snow && draw}<span class="cap" style:background-image={draw.cap("bar", Math.max(width, 240), 6)}
        ></span>{/if}
      <button
        class="summary"
        onclick={inspect}
        aria-label={t("游戏详情")}
        style:--peek-width={Math.sqrt((compactLayout ? 7200 : 19500) * ratio) + "px"}
      >
        {#key game.id}
          <Cover {game} hero />
          <span class="info"
            ><b lang={textLang(game.title)} data-title={game.id}>{game.title}</b>
            <small>
              {#if game.offline === "unlinked"}
                {t("尚未关联本机游戏文件夹")}
              {:else if small.current}
                {lastPlayedLabel(game.lastPlayed, library.now)}
              {:else}
                {[bylineLabel(game.brand, game.year), lastPlayedLabel(game.lastPlayed, library.now), playTimeLabel(game.playMinutes)]
                  .filter(Boolean)
                  .join(" · ")}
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
    /* Anchor the paper to the page. Header height is reported one layout
       after a toolbar wrap and should only affect the sticker inset. */
    position: absolute;
    inset: 0;
    isolation: isolate;
    overflow: auto;
    overflow-x: hidden;
    --top: calc(32px + var(--head-size));
    --bottom: calc(var(--safe-bottom) + 190px);
    overscroll-behavior: none;
    scroll-padding-block: calc(38px + var(--head-size)) 180px;
    scrollbar-width: none;
    overflow-anchor: none;
  }
  .shelf::-webkit-scrollbar {
    display: none;
  }
  /* Translated stickers must not extend the scroll range past the illustration. */
  .sheet {
    position: relative;
    box-sizing: border-box;
    min-height: 100%;
    padding: var(--top) max(var(--safe-right), var(--edge)) var(--bottom) max(var(--safe-left), var(--edge));
    overflow: clip;
  }
  .sky,
  .burst {
    position: absolute;
    inset: 0;
    pointer-events: none;
  }
  .sky {
    z-index: -1;
    background: linear-gradient(180deg, var(--sky-top), var(--sky-bottom, var(--sky-top)));
  }
  .empty-collage {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 10px;
    padding: 40px 16px;
    text-align: center;
    color: var(--fg2);
  }
  .empty-collage p { margin: 0; }
  .empty-acts {
    display: inline-flex;
    align-items: center;
    gap: var(--inline-gap);
  }
  .empty-btn {
    all: unset;
    box-sizing: border-box;
    min-height: var(--action-height);
    padding: 0 var(--action-padding);
    border-radius: var(--radius-pill);
    background: var(--surface, var(--field));
    color: var(--surface-fg, var(--fg));
    box-shadow: var(--float-shadow);
    font-size: var(--text-body);
    font-weight: 500;
    cursor: pointer;
  }
  .empty-btn:disabled { opacity: 0.6; cursor: default; }
  .empty-btn:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .viewport-overlay {
    position: sticky;
    top: 0;
    left: 0;
    width: 100%;
    height: 0;
    overflow: visible;
    z-index: -1;
    pointer-events: none;
  }
  .ground {
    position: absolute;
    left: 0;
    right: 0;
    top: var(--shelf-height);
    translate: 0 -100%;
    background-size: 100% 100%;
    background-repeat: no-repeat;
  }
  .curtain {
    position: absolute;
    left: 0;
    top: 0;
    width: 100%;
    height: var(--shelf-height);
  }
  .motifs {
    position: absolute;
    inset: 0;
    z-index: -3;
    pointer-events: none;
    background-image: var(--paper);
    background-size: 100% var(--tile-height);
    background-repeat: repeat-y;
  }
  .motifs.fitting {
    transform-origin: left;
    will-change: transform;
  }
  .burst {
    z-index: 14;
    overflow: hidden;
  }
  @media (prefers-reduced-motion: no-preference) {
    .cats i {
      transition: translate 0.32s ease-out;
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
    z-index: 0;
    pointer-events: none;
  }
  /* Let the compositor reuse the rotated covers at different scales. */
  .stickers.zoomable { will-change: transform; }
  .stickers {
    position: relative;
    --bd: 6px;
    --corner: 19px;
    --ring-size: 5px;
  }
  .stickers.compact {
    --lift: 1.07;
    --bd: 4px;
    --corner: 14px;
    --ring-size: 3.5px;
  }
  .sticker {
    all: unset;
    position: absolute;
    z-index: var(--z);
    cursor: pointer;
    user-select: none;
    -webkit-touch-callout: none;
  }
  /* Leave space for captions, rotated corners and lifted shadows. */
  @supports (overflow-clip-margin: 140px) {
    .sticker {
      overflow: clip;
      content-visibility: auto;
      overflow-clip-margin: 140px;
    }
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
  :global(:root) .sticker:not(:disabled):active,
  :global(:root) .sticker:global(.dragging),
  :global(:root) .sticker:global(.lifted) {
    opacity: 1;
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
      transform 0.3s var(--ease-bounce),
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
  .paper :global(.art:not(.placeholder)) {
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
    font-size: 13px;
    line-height: 26px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    padding: 0 10px;
    border-radius: 0 0 9px 9px;
  }
  .caption {
    background: var(--tag);
    color: white;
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
    padding-inline: 5px;
    border-radius: 12px;
    font-size: 11px;
    line-height: 20px;
  }
  .fallback {
    position: absolute;
    inset: 0;
    margin: auto;
    width: fit-content;
    height: fit-content;
    max-width: 80%;
    max-height: 80%;
    padding: 3px 10px;
    border-radius: 8px;
    background: rgba(255, 255, 255, 0.86);
    color: #212535;
    text-align: center;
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
  .snowfall {
    position: absolute;
    inset: 0;
    pointer-events: none;
    z-index: 4;
    contain: strict;
  }
  .snow {
    position: absolute;
    inset: calc(-1 * var(--distance)) -20px 0;
    background-size: var(--distance);
    will-change: transform;
    animation:
      fall linear infinite,
      sway ease-in-out alternate infinite,
      develop ease both;
  }
  .snowfall.paused .snow {
    animation-play-state: paused;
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
      width: 44px;
      height: 44px;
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
        transform 0.3s var(--ease-bounce),
        color 0.36s ease 0.26s,
        background-color 0.36s ease 0.26s;
    }
    .player :global(.collage .primary:focus-visible) {
      transform: rotate(12deg) scale(1.05);
    }
    .summary :global(.cv.hero) {
      animation: stick 0.46s var(--ease-pop);
    }
    .info {
      animation: caption-in 0.26s ease-out;
    }
    .cap {
      animation: develop 0.65s ease-out;
    }
    .paper {
      transition:
        transform 0.36s var(--ease-bounce),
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
