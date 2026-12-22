<script module lang="ts">
  const flower =
    "polygon(" +
    Array.from({ length: 144 }, (_, i) => {
      const a = (Math.PI * i) / 72,
        r = 46 + 3.8 * Math.cos(a * 12);
      return `${50 + r * Math.cos(a)}% ${50 + r * Math.sin(a)}%`;
    }).join(",") +
    ")";
</script>

<script lang="ts">
  import { libraryOnly } from "../lib/bridge";
  import { onDestroy, onMount, tick, untrack } from "svelte";
  import { MediaQuery, SvelteMap } from "svelte/reactivity";
  import { fade, fly } from "svelte/transition";
  import "../collage.css";
  import { ACCENTS } from "../lib/settings-form.svelte";
  import { permissionBlocked } from "../lib/android-access.svelte";
  import { adjacentCard, cardDrag } from "../lib/card-drag";
  import { spread, settleZoom } from "../lib/collage-motion";
  import { paperOffset, stickers, stickerTraits, variation } from "../lib/collage";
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
  const reduced = new MediaQuery("(prefers-reduced-motion: reduce)");
  const systemDark = new MediaQuery("(prefers-color-scheme: dark)");
  const dark = $derived(prefs.theme === "dark" || (prefs.theme === "system" && systemDark.current));
  const snow = $derived(prefs.accent === "blue" && dark);
  const ratios = new SvelteMap<string, number>();
  let board = $state<HTMLElement>();
  let scroller = $state<HTMLElement>();
  let available = $state(0),
    width = $state(0),
    sceneHeight = $state(0);
  let pinchAt = $state.raw<{ x: number; y: number }>();
  let density = 1;
  let factor = 1;
  let lastMultiplier = 1;
  let frame = 0;
  let ratioFrame = 0;
  let overlapFrame = 0;
  let lastOverlap = -1;
  const pendingRatios = new Map<string, number>();
  onDestroy(() => {
    cancelAnimationFrame(frame);
    cancelAnimationFrame(ratioFrame);
    cancelAnimationFrame(overlapFrame);
    pendingRatios.clear();
    onoverlap?.(0);
  });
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
    const busy = !!pinchAt || !!preview;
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
        if (grid === board && !pinchAt && !preview && before.positions.length === layout.positions.length) {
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

  const captions = $derived(!compactLayout && prefs.cardText !== "hidden");
  const shapes = $derived(items.map((g) => stickerTraits(g.id)));
  const tiles = $derived(items.map((g, i) => ({
    id: g.id, traits: shapes[i]!, ratio: ratios.get(g.coverUrl ?? "") ?? 5 / 7,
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
  // Limit the size of a single SVG texture on very long shelves.
  const repeats = $derived(Math.max(1, Math.ceil(sceneHeight / 3600)));
  // Mobile paper repeats independently of the sticker count. Pinching must
  // not regenerate and decode a full-page SVG as the rows change.
  const tileHeight = $derived(compactLayout ? width * 3 : Math.round(sceneHeight / repeats));
  const textureHeight = $derived(
    compactLayout ? 1170 : Math.min(3600, Math.ceil((tileHeight * 1280) / Math.max(300, width) / 64) * 64),
  );
  let lastCats: { s: string }[] = [];
  const cats = $derived.by(() => {
    if (prefs.accent !== "graphite" || !draw || !width) return (lastCats = []);
    if (preview || pinchAt) return lastCats;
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
    ratioFrame = 0;
    if (!pendingRatios.size) return;
    for (const [url, value] of pendingRatios) {
      if (ratios.get(url) !== value) ratios.set(url, value);
    }
    pendingRatios.clear();
    if (ratios.size > items.length + 32) {
      const live = new Set(items.map((g) => g.coverUrl).filter((u): u is string => !!u));
      for (const url of ratios.keys()) {
        if (!live.has(url)) ratios.delete(url);
      }
    }
  }
  function ratio(url: string, value: number) {
    if (!(value > 0) || ratios.get(url) === value) return;
    pendingRatios.set(url, value);
    if (!ratioFrame) ratioFrame = requestAnimationFrame(flushRatios);
  }
  // Scrolling only parks the player. A cleared selection must never be
  // reconstructed by a delayed scroll event.
  let moving = $state(false);
  let touching = $state(false);
  let revealing = false;
  let idle: ReturnType<typeof setTimeout> | undefined;
  const parked = $derived(moving || !!preview || pinchAt !== undefined);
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
      !libraryOnly && e.key === "Enter" &&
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
    if (!board || !scroller) return apply();
    const before = scroller.scrollTop;
    await resize(board, scroller, apply, at);
    if (scroller) holdPaper(scroller.scrollTop - before);
  }
  // Input may arrive in bursts or at half the screen refresh rate. Keep only
  // the latest target and interpolate smoothly on any refresh rate (60–240Hz).
  let lastZoomTick = 0;
  function drawZoom(now: number) {
    frame = 0;
    if (!board || !pinchAt) {
      lastZoomTick = 0;
      return;
    }
    const target = density / scale;
    const dt = lastZoomTick ? Math.min((now - lastZoomTick) / 1000, 0.05) : 1 / 120;
    lastZoomTick = now;
    const alpha = 1 - Math.exp(-dt * 48);
    factor = reduced.current || Math.abs(target - factor) < .001 ? target : factor + (target - factor) * alpha;
    board.style.transform = `scale(${factor})`;
    if (factor !== target) frame = requestAnimationFrame(drawZoom);
    else lastZoomTick = 0;
  }

  function pinch(multiplier: number, at: { x: number; y: number }) {
    if (fitting || !board || !scroller || !items.length || !(multiplier > 0) || !Number.isFinite(multiplier)) return;
    // Reverse immediately after hitting a limit, even on a long wheel gesture.
    const value = pinchAt ? density * (multiplier / lastMultiplier) : scale * multiplier;
    previewSize(value, at);
    lastMultiplier = multiplier;
  }

  export function slider(value: number, commit: boolean) {
    if (!scroller || !board || !items.length || fitting) {
      if (commit) {
        scale = prefs.stickerScale = value;
        savePrefs();
      }
      return;
    }
    if (!pinchAt) {
      const r = scroller.getBoundingClientRect();
      previewSize(value, { x: r.left + r.width / 2, y: r.top + Math.min(r.height / 2, 190) });
    } else {
      previewSize(value, pinchAt);
    }
    if (commit) void finishPinch();
  }

  function previewSize(value: number, at: { x: number; y: number }) {
    if (!board) return;
    if (!pinchAt) {
      const rect = board.getBoundingClientRect();
      pinchAt = at;
      lastMultiplier = 1;
      board.style.transformOrigin = `${at.x - rect.left}px ${at.y - rect.top}px`;
    }
    density = Math.min(1.55, Math.max(0.65, value));
    if (!frame && density / scale !== factor) frame = requestAnimationFrame(drawZoom);
  }

  async function finishPinch() {
    cancelAnimationFrame(frame);
    frame = 0;
    lastZoomTick = 0;
    lastMultiplier = 1;
    if (!pinchAt || !board || !scroller) return;
    const grid = board, shelf = scroller;
    const before = layout, point = pinchAt, shown = factor;
    const scroll = shelf.scrollTop;
    const rect = grid.getBoundingClientRect();
    grid.style.transform = "";
    grid.style.transformOrigin = "";
    pinchAt = undefined;
    factor = 1;
    const next = Math.round(density * 20) / 20;
    if (scale === next && shown === 1) return;
    if (scale !== next) {
      scale = prefs.stickerScale = next;
      savePrefs();
    }
    await tick();
    if (grid === board && !pinchAt && before.positions.length === layout.positions.length) {
      settleZoom(grid, shelf, before, layout, point, rect, shown, reduced.current);
      holdPaper(shelf.scrollTop - scroll);
    }
  }

  // Only compensate automatic scroll corrections, never a user scroll.
  // A new frame starts at the corrected position. The layers underneath
  // stay exactly where they were on screen until the new paper covers them.
  let correction = $state(0);
  function holdPaper(delta: number) {
    if (delta && !reduced.current) correction += delta;
  }
  type Frame = {
    key: string; url: string; height: number; texture: number; compact: boolean;
    correction: number; wave: boolean; finished?: Promise<void>;
  };
  let frames = $state.raw<Frame[]>([]);
  const current = $derived(frames.at(-1));
  const previous = $derived(frames.at(-2));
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

  // Reuse the exact SVG across recolors and visits to the same texture
  // size while keeping peak decoded bitmap memory tightly bounded.
  const papers = new Map<string, { url: string; ready: Promise<void> }>();
  function paperKey(accent: Accent, night: boolean, compact: boolean, texture: number) {
    return `${accent}-${night}-${compact}-${texture}`;
  }
  function trimPapers(limit: number) {
    if (papers.size <= limit) return;
    for (const [id, candidate] of papers) {
      if (papers.size <= limit) break;
      if (frames.some((layer) => layer.url === candidate.url)) continue;
      URL.revokeObjectURL(candidate.url);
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
    let img: HTMLImageElement | null = new Image();
    img.src = url;
    // Release the detached HTMLImageElement reference once decoded so the
    // browser does not pin an extra full-page bitmap beside the CSS cache.
    const ready = img.decode().catch(() => {}).finally(() => { img = null; });
    const entry = { url, ready };
    papers.set(key, entry);
    trimPapers(compact ? 3 : 4);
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
    for (const { url } of papers.values()) URL.revokeObjectURL(url);
    papers.clear();
  });

  // Warm at most 2 nearby illustrations between gestures to stay within the
  // bounded paper cache without spiking Retina/mobile bitmap RAM.
  $effect(() => {
    const art = draw;
    if (!art || !palette || previous || fitting || pinchAt || preview || !width || !sceneHeight) return;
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

  // Keep the existing illustration through every intermediate row count.
  // Decode the replacement before starting either animation.
  $effect(() => {
    const art = draw,
      accent = prefs.accent,
      night = dark,
      key = accent + night;
    if (!art || !width || !sceneHeight || fitting || !tileHeight) return;
    const old = untrack(() => current);
    const recolor = !!old && old.key !== key;
    const motion = !reduced.current;
    const compact = compactLayout;
    const height = tileHeight, texture = textureHeight, shift = correction;
    if (!recolor && old && (pinchAt !== undefined || preview ||
      (height === old.height && texture === old.texture && compact === old.compact &&
        paperOffset(shift - old.correction, height) === 0))) return;
    let stale = false;
    async function render() {
      // Keep overlapping reveals intact. During a burst of taps only the
      // latest request waits for room behind the three active transitions.
      if (motion && frames.length >= 4) await frames[1]?.finished;
      if (stale) return;
      const { url, ready } = paper(art!, accent, night, compact, texture);
      await ready;
      if (stale) return;
      const layer: Frame = { key, url, height, texture, compact, correction: shift, wave: recolor };
      if (!motion || !old) {
        stopMotion?.();
        frames = [layer];
        return;
      }
      frames = [...frames, layer];
      await tick();
      if (!scene || !board || !burst || !frames.includes(layer)) return;
      const drawing = scene.querySelector<HTMLElement>(".drawing")!;
      let reveal: Animation;
      if (recolor) {
        // Only the foreground effects belong to the last tap. An unfinished
        // paper wave must keep its mask when a new one starts above it.
        stopMotion?.();
        const source = origin ?? { x: innerWidth * 0.8, y: 60 };
        const effects = spread(scene, board, burst, source, art!.motif(accent, night), compact, ++serial, layout);
        reveal = effects.reveal;
        const timer = setTimeout(effects.clear, 1680);
        stopMotion = () => {
          clearTimeout(timer);
          effects.clear();
        };
      } else {
        reveal = drawing.animate({ opacity: [0, 1] }, { duration: 420, easing: "ease-in-out" });
      }
      layer.finished = reveal.finished.then(() => {
        const index = frames.indexOf(layer);
        if (index > 0) frames = frames.slice(index);
      }, () => {});
    }
    // A scroll correction precedes the new sheet height from ResizeObserver.
    // Coalesce both into one blend, including when the old texture is cached.
    let timer: ReturnType<typeof setTimeout> | undefined;
    if (old && !recolor && motion) timer = setTimeout(() => void render(), 90);
    else if (papers.has(paperKey(accent, night, compact, texture))) untrack(() => void render());
    else timer = setTimeout(() => void render(), 0);
    return () => {
      stale = true;
      clearTimeout(timer);
    };
  });
</script>

<svelte:window bind:innerHeight={windowHeight} onkeydown={keys} onclick={blank} onclickcapture={remember} />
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
  use:gridZoom={{ enabled: prefs.pinchZoom, continuous: true, onpinch: pinch, onend: finishPinch }}
>
  <div class="sheet" style:--top={fitting ? inset + "px" : undefined} bind:clientHeight={sceneHeight}>
    <div class="scene" class:fitting class:compact={compactLayout} aria-hidden="true" bind:this={scene}>
      {#each frames as layer (layer)}
        {@const offset = paperOffset(correction - layer.correction, layer.height)}
        {#if layer !== frames[0] && layer.wave}<div class="rim"></div>{/if}
        <div
          class:compact={layer.compact}
          class:under={layer !== current}
          class:drawing={layer === current}
          style:width={fitting ? paperWidth + "px" : undefined}
          style:transform={fitting ? `scaleX(${paperScale})` : undefined}
          style:--paper={`url("${layer.url}")`}
          style:--tile-height={layer.height + "px"}
          style:background-position-y={layer.compact && offset ? offset + "px" : undefined}
        >
          <!-- A single repeating phone texture is cheaper than many short
               layers. Cull the much larger desktop vectors one tile at a time. -->
          {#if !layer.compact}
            {#each Array(Math.ceil((sceneHeight - offset) / layer.height)) as _}
              <div class="texture" style:top={offset ? offset + "px" : undefined}></div>
            {/each}
          {/if}
        </div>
      {/each}
      {#if cats.length}
        <div class="cats" in:fade={{ duration: reduced.current ? 0 : 220 }} out:fade={{ duration: reduced.current ? 0 : 260 }}>
          {#each cats as cat}<i style={cat.s}></i>{/each}
        </div>
      {/if}
    </div>
    <div class="stickers-flow" use:fadeOnFilter={{ filter, axis: "x" }}>
      {#if !items.length}<p>{t("没有匹配的游戏")}</p>{/if}
      <!-- Keep the painted board at its packed size. Only the scroll extent
           and compositor transform follow intermediate window widths. -->
      <div bind:clientWidth={available} style:height={fitting ? pivot + (layout.height - pivot) * fit + "px" : undefined}>
        <div
          class="grid stickers"
          data-stickers
          class:zoomable={!!pinchAt || fitting}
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
              if (!libraryOnly && !blocked && !game.offline) nav.go({ name: "launch", gameId: game.id });
            }}
          >
            <!-- Keep the layout animation independent of the paper's rotation. -->
            <span class="mount"
              ><span class="paper">
                <Cover {game} measure={ratio} lazy={i >= 24} windowed />
                {#if !game.coverUrl}<span class="fallback">{game.title}</span>{/if}
                {#if prefs.dimOfflineCards && (game.offline || blocked)}<span class="badge"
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
    </div>
  </div>
</main>
<div class="burst" bind:this={burst} aria-hidden="true"></div>
{#if snow && draw && !reduced.current}
  <div class="snowfall" class:paused out:fade={{ duration: reduced.current ? 0 : 300 }}>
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
        style:--peek-width={Math.sqrt((compactLayout ? 7200 : 19500) * ratio) + "px"}
      >
        {#key game.id}
          <Cover {game} hero />
          <span class="info"
            ><b lang="ja">{game.title}</b>
            <small>
              {#if small.current}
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
  .scene:not(.compact) {
    /* Zooming the foreground should reuse the already painted paper. */
    contain: strict;
    transform: translateZ(0);
  }
  .scene {
    z-index: -2;
    overflow: hidden;
  }
  .fitting .drawing,
  .fitting .under {
    transform-origin: left;
    will-change: transform;
  }
  .drawing.compact,
  .under.compact {
    background-image: var(--paper);
    background-size: 100% var(--tile-height);
    background-repeat: repeat-y;
  }
  .texture {
    position: relative;
    height: var(--tile-height);
    background-image: var(--paper);
    background-size: 100% 100%;
    background-repeat: no-repeat;
  }
  .rim {
    background: var(--frame);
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
