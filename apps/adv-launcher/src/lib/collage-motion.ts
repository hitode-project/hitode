import {
  COLLAGE_GEARS,
  gearToScale,
  rowRange,
  scaleToGear,
  variation,
  type stickers,
} from "./collage.ts";
import { EASE } from "./motion.ts";
import { holdCovers } from "./grid-zoom.ts";

export type Point = { x: number; y: number };

const REFLOW = "reflow";

type Layout = ReturnType<typeof stickers>;

// A second gesture can finish before the first reflow does. Retain only
// running transforms and sample their eased progress without a style read.
type Flight = { animation: Animation; dx: number; dy: number; sx: number; sy: number };
const flights = new WeakMap<Element, Flight>();

/** The sticker layout already has every box. Only read the board, never
 * force a DOM measurement or start two animations for every game. */
export function settleZoom(
  grid: HTMLElement,
  shelf: HTMLElement,
  before: Layout,
  after: Layout,
  point: Point,
  rect: DOMRect,
  factor: number,
  reduced: boolean,
  windowResize = false,
) {
  const x = (point.x - rect.left) / factor,
    y = (point.y - rect.top) / factor;
  let distance = Infinity,
    anchor = 0;
  const edge = 2 * before.border;
  for (const [i, p] of before.positions.entries()) {
    // A card above the window can be closer to the top edge than the
    // first visible card. Anchoring to it moves the visible row away.
    if (windowResize && p.y + p.h + edge < y) continue;
    const dx = Math.max(0, p.x - x, x - p.x - p.w - edge);
    const dy = Math.max(0, p.y - y, y - p.y - p.h - edge);
    if (dx * dx + dy * dy < distance) {
      anchor = i;
      distance = dx * dx + dy * dy;
      if (!distance) break;
    }
  }
  const from = before.positions[anchor],
    to = after.positions[anchor];
  if (!from || !to) return;
  const border = 2 * after.border;
  const along = windowResize ? 0 : Math.max(0, Math.min(1, (y - from.y) / (from.h + edge)));
  const top = windowResize && y > 0 ? from.y - y : rect.top + factor * (from.y + along * (from.h + edge));
  if (!windowResize || shelf.scrollTop > 0) {
    shelf.scrollTop += grid.getBoundingClientRect().top + to.y + along * (to.h + border) - top;
  }
  if (reduced) return;
  const end = grid.getBoundingClientRect();
  const bottom = innerHeight + 60;
  const visible = (py: number, h: number) => py + h > -60 && py < bottom;
  const starts = rowRange(before, (-60 - rect.top) / factor, (bottom - rect.top) / factor);
  const ends = rowRange(after, -60 - end.top, bottom - end.top);
  const limit = Math.max(starts.end, ends.end);
  for (let i = Math.min(starts.start, ends.start); i < limit; i++) {
    const p = after.positions[i]!;
    const old = before.positions[i]!;
    const tile = grid.children[i];
    if (!tile) continue;
    const prior = flights.get(tile);
    const remaining = prior ? 1 - (prior.animation.effect?.getComputedTiming().progress ?? 1) : 0;
    const oldW = (old.w + edge) * factor,
      oldH = (old.h + edge) * factor;
    const centerX = rect.left + old.x * factor + oldW / 2 + (prior?.dx ?? 0) * remaining * factor;
    const centerY = rect.top + old.y * factor + oldH / 2 + (prior?.dy ?? 0) * remaining * factor;
    const w = oldW * (1 + ((prior?.sx ?? 1) - 1) * remaining);
    const h = oldH * (1 + ((prior?.sy ?? 1) - 1) * remaining);
    prior?.animation.cancel();
    if (!visible(centerY - h / 2, h) && !visible(end.top + p.y, p.h + border)) continue;
    const dx = centerX - end.left - p.x - (p.w + border) / 2;
    const dy = centerY - end.top - p.y - (p.h + border) / 2;
    const sx = w / (p.w + border),
      sy = h / (p.h + border);
    if (Math.abs(dx) + Math.abs(dy) < 0.5 && Math.abs(sx - 1) + Math.abs(sy - 1) < 0.002) continue;
    // A card wrapping across the entire window needs more time than one
    // moving only a few pixels. All cards finish within the same short beat.
    const duration = windowResize ? 300 + Math.min(140, Math.hypot(dx, dy) * 0.13) : 220;
    const easing = windowResize ? "cubic-bezier(.36,.04,.24,1)" : EASE.enter;
    const animation = tile.animate(
      { transform: [`translate3d(${dx}px, ${dy}px, 0) scale(${sx}, ${sy})`, "none"] },
      { id: REFLOW, duration, easing },
    );
    if (Math.abs(sx - 1) + Math.abs(sy - 1) > 0.01) {
      const paper = tile.firstElementChild?.firstElementChild as HTMLElement | null | undefined;
      const cv = paper?.firstElementChild as HTMLElement | null | undefined;
      const bd = after.border,
        corner = bd === 4 ? 14 : 19,
        inner = corner - bd;
      paper?.animate(
        [
          { borderRadius: `${corner / sx}px / ${corner / sy}px`, padding: `${bd / sy}px ${bd / sx}px` },
          { borderRadius: `${corner}px`, padding: `${bd}px` },
        ],
        { id: REFLOW, duration, easing },
      );
      cv?.animate(
        [{ borderRadius: `${inner / sx}px / ${inner / sy}px` }, { borderRadius: `${inner}px` }],
        { id: REFLOW, duration, easing },
      );
    }
    flights.set(tile, { animation, dx, dy, sx, sy });
    animation.onfinish = animation.oncancel = () => {
      if (flights.get(tile)?.animation === animation) flights.delete(tile);
    };
  }
}

/** The gear spring: settles in about a quarter second, overshooting a few percent. */
const OMEGA = 22;
const ZETA = 0.74;
/** Within a gear the stickers follow this share of the pinch… */
const STICK = 0.28;
/** …and never drift more than this fraction of a gear from it, past the ends too. */
const REACH = 0.36;
/** How far past halfway the fingers go before the next gear takes over. */
const HYSTERESIS = 0.08;
/** Stickers this far off screen still move, so none pops in at an edge. */
const MARGIN = 360;

type PinchRest = (gear: number, scrollTop: number, clear: () => void, anchor: { index: number; along: number; y: number }) => void;

/**
 * Stepped pinch over the collage board played with compositor transforms alone.
 * Stickers flow continuously between adjacent density gears, clicking from one
 * stop to the next with a haptic tick, and commit with zero layout jump once
 * the spring comes to rest.
 */
export class CollagePinch {
  #grid: HTMLElement;
  #scroller: HTMLElement;
  #cards: HTMLElement[];
  #width: number;
  #build: (gear: number) => Layout;
  #onrest: PinchRest;
  #releaseCovers: () => void;
  #ontick: (() => void) | undefined;
  #layouts = new Map<number, Layout>();

  #n0: number;
  #left: number;
  #top: number;
  #top0: number;
  #scroll0: number;
  #clientHeight: number;
  #chromeHeight: number;
  #view: { top: number; bottom: number };
  #reduced: boolean;

  #g: number;
  #v = 0;
  #target: number;
  #gear: number;
  #shift = 0;
  #held = false;
  #wanted = 0;
  #lastMultiplier = 1;
  #at: Point = { x: 0, y: 0 };
  #anchor = { index: 0, along: 0 };
  #frame = 0;
  #then = 0;
  #touched = new Map<HTMLElement, { paper: HTMLElement; cover: HTMLElement; scale: number; visible: boolean }>();

  constructor(
    grid: HTMLElement,
    scroller: HTMLElement,
    gear: number,
    initialLayout: Layout,
    width: number,
    reduced: boolean,
    build: (gear: number) => Layout,
    onrest: PinchRest,
    ontick?: () => void,
  ) {
    this.#grid = grid;
    this.#scroller = scroller;
    this.#releaseCovers = holdCovers(scroller);
    this.#cards = [...grid.children] as HTMLElement[];
    this.#width = width;
    this.#reduced = reduced;
    this.#build = build;
    this.#onrest = onrest;
    this.#ontick = ontick;
    this.#n0 = this.#g = this.#target = this.#gear = gear;
    this.#layouts.set(gear, initialLayout);

    for (const animation of grid.getAnimations({ subtree: true })) {
      if (animation.id === REFLOW) animation.cancel();
    }
    const gridRect = grid.getBoundingClientRect();
    const viewRect = scroller.getBoundingClientRect();
    this.#left = gridRect.left;
    this.#top = this.#top0 = gridRect.top;
    this.#scroll0 = scroller.scrollTop;
    this.#clientHeight = scroller.clientHeight;
    const sheet = grid.closest<HTMLElement>(".sheet");
    const padBottom = sheet ? parseFloat(getComputedStyle(sheet).paddingBottom) || 0 : 0;
    this.#chromeHeight = gridRect.top - viewRect.top + this.#scroll0 + padBottom;
    this.#view = { top: viewRect.top, bottom: viewRect.bottom };
    grid.classList.add("zoomable");
  }

  get active(): boolean {
    return this.#held || this.#frame !== 0;
  }

  pull(multiplier: number, at: Point): void {
    if (!(multiplier > 0) || !Number.isFinite(multiplier) || !this.#cards.length) return;
    if (!this.#held) this.#grab(at);
    const hi = COLLAGE_GEARS.length - 1;
    const ratio = multiplier / this.#lastMultiplier;
    this.#lastMultiplier = multiplier;
    // Clamp dead travel past the ends so reversing a long wheel burst responds at once.
    const wanted = (this.#wanted = Math.min(
      hi + 0.85,
      Math.max(-0.85, scaleToGear(gearToScale(this.#wanted) * ratio)),
    ));
    if (Math.abs(wanted - this.#gear) > 0.5 + HYSTERESIS) {
      const next = Math.min(Math.max(Math.round(wanted), 0), hi);
      if (next !== this.#gear) {
        this.#gear = next;
        this.#ontick?.();
      }
    }
    this.#target = this.#gear + REACH * Math.tanh((STICK * (wanted - this.#gear)) / REACH);
    this.#run();
  }

  release(): void {
    if (!this.#held) return;
    this.#held = false;
    this.#target = this.#gear;
    this.#run();
  }

  cancel(): void {
    if (this.#frame) {
      cancelAnimationFrame(this.#frame);
      this.#frame = 0;
    }
    this.#held = false;
    this.#clear();
  }

  #grab(at: Point): void {
    this.#held = true;
    this.#top = this.#top0 - (this.#scroller.scrollTop - this.#scroll0);
    this.#wanted = this.#g;
    this.#lastMultiplier = 1;
    this.#at = at;
    const index = this.#nearest(at);
    const box = this.#place(index, this.#g);
    const top = this.#top + box.y + this.#shift;
    this.#anchor = {
      index,
      along: box.h > 0 ? Math.max(0, Math.min(1, (at.y - top) / box.h)) : 0,
    };
  }

  #run(): void {
    if (this.#frame) return;
    this.#then = performance.now();
    this.#frame = requestAnimationFrame(this.#tick);
  }

  #tick = (now: number): void => {
    this.#frame = 0;
    const dt = Math.max(0, Math.min((now - this.#then) / 1000, 1 / 30));
    this.#then = now;
    if (this.#reduced) {
      this.#g = this.#target;
      this.#v = 0;
    } else {
      this.#v += (OMEGA * OMEGA * (this.#target - this.#g) - 2 * ZETA * OMEGA * this.#v) * dt;
      this.#g += this.#v * dt;
    }
    const converged = Math.abs(this.#g - this.#target) < 0.002 && Math.abs(this.#v) < 0.02;
    if (converged) {
      this.#g = this.#target;
      this.#v = 0;
    }
    this.#render();
    if (converged) {
      if (!this.#held) {
        const finalScroll = Math.max(0, this.#scroller.scrollTop - this.#shift);
        const box = this.#place(this.#anchor.index, this.#gear);
        this.#onrest(this.#gear, finalScroll, () => this.#clear(), {
          ...this.#anchor, y: box.y + this.#anchor.along * box.h,
        });
      }
    } else {
      this.#frame = requestAnimationFrame(this.#tick);
    }
  };

  #layout(gear: number): Layout {
    let cached = this.#layouts.get(gear);
    if (!cached) {
      cached = this.#build(gear);
      this.#layouts.set(gear, cached);
    }
    return cached;
  }

  #heightAt(g: number): number {
    const last = COLLAGE_GEARS.length - 1;
    if (g <= 0) return this.#layout(0).height * (gearToScale(g) / COLLAGE_GEARS[0]);
    if (g >= last) return this.#layout(last).height * (gearToScale(g) / COLLAGE_GEARS[last]!);
    const k = Math.floor(g),
      f = g - k;
    return this.#layout(k).height * (1 - f) + this.#layout(k + 1).height * f;
  }

  #place(i: number, g: number): { x: number; y: number; w: number; h: number } {
    const last = COLLAGE_GEARS.length - 1;
    if (g < 0 || g > last) {
      const end = g < 0 ? 0 : last;
      const lay = this.#layout(end);
      const p = lay.positions[i]!,
        edge = 2 * lay.border;
      const s = gearToScale(g) / COLLAGE_GEARS[end]!;
      const cx = this.#width / 2;
      const w = (p.w + edge) * s,
        h = (p.h + edge) * s;
      return {
        x: cx + (p.x + (p.w + edge) / 2 - cx) * s - w / 2,
        y: p.y * s,
        w,
        h,
      };
    }
    const k = Math.min(last - 1, Math.floor(g)),
      f = g - k;
    const aL = this.#layout(k),
      pA = aL.positions[i]!,
      eA = 2 * aL.border;
    if (f === 0) return { x: pA.x, y: pA.y, w: pA.w + eA, h: pA.h + eA };
    const bL = this.#layout(k + 1),
      pB = bL.positions[i]!,
      eB = 2 * bL.border;
    const wA = pA.w + eA,
      hA = pA.h + eA;
    return {
      x: pA.x + (pB.x - pA.x) * f,
      y: pA.y + (pB.y - pA.y) * f,
      w: wA + (pB.w + eB - wA) * f,
      h: hA + (pB.h + eB - hA) * f,
    };
  }

  #nearest(at: Point): number {
    const x = at.x - this.#left;
    const y = at.y - this.#top - this.#shift;
    let best = 0,
      distance = Infinity;
    const n = this.#cards.length;
    for (let i = 0; i < n; i++) {
      const p = this.#place(i, this.#g);
      const dx = Math.max(0, p.x - x, x - p.x - p.w);
      const dy = Math.max(0, p.y - y, y - p.y - p.h);
      const d = dx * dx + dy * dy;
      if (d < distance) {
        best = i;
        distance = d;
        if (!d) break;
      }
    }
    return best;
  }

  #render(): void {
    const scroll = this.#scroller.scrollTop;
    this.#top = this.#top0 - (scroll - this.#scroll0);
    const g = this.#g;
    const anchor = this.#place(this.#anchor.index, g);
    const keep = this.#at.y - this.#top - anchor.y - this.#anchor.along * anchor.h;
    const maxScroll = Math.max(0, this.#chromeHeight + this.#heightAt(g) - this.#clientHeight);
    this.#shift = Math.min(Math.max(keep, scroll - maxScroll), scroll);

    const vTop = this.#view.top - MARGIN;
    const vBottom = this.#view.bottom + MARGIN;
    const base = this.#layout(this.#n0);
    const r0 = rowRange(base, vTop - this.#top, vBottom - this.#top);

    const last = COLLAGE_GEARS.length - 1;
    const k0 = Math.max(0, Math.min(last, Math.floor(g)));
    const k1 = Math.max(0, Math.min(last, Math.ceil(g)));
    const s = g < 0 ? gearToScale(g) / COLLAGE_GEARS[0] : g > last ? gearToScale(g) / COLLAGE_GEARS[last]! : 1;
    const localTop = (vTop - this.#top - this.#shift) / s;
    const localBottom = (vBottom - this.#top - this.#shift) / s;
    const rk0 = rowRange(this.#layout(k0), localTop, localBottom);
    const rk1 = k1 === k0 ? rk0 : rowRange(this.#layout(k1), localTop, localBottom);

    const start = Math.min(r0.start, rk0.start, rk1.start);
    const end = Math.min(this.#cards.length, Math.max(r0.end, rk0.end, rk1.end));

    const bd = base.border;
    const corner = bd === 4 ? 14 : 19;
    const e0 = 2 * bd;
    for (let i = start; i < end; i++) {
      const card = this.#cards[i]!;
      const from = base.positions[i]!;
      const to = this.#place(i, g);
      // The two bounding rows may be hundreds of stickers apart deep in
      // the shelf. Only the original and interpolated window need layers.
      const top = this.#top + to.y + this.#shift;
      if ((i < r0.start || i >= r0.end) && (top + to.h < vTop || top > vBottom)) continue;
      let tile = this.#touched.get(card);
      if (!tile) {
        const paper = card.firstElementChild!.firstElementChild as HTMLElement;
        const cover = paper.firstElementChild as HTMLElement;
        tile = { paper, cover, scale: 1, visible: true };
        this.#touched.set(card, tile);
        card.style.transformOrigin = "0 0";
        card.style.willChange = "transform";
      }
      tile.visible = true;
      const sx = to.w / (from.w + e0);
      const sy = to.h / (from.h + e0);
      const s = (sx + sy) * 0.5;
      card.style.transform = `translate3d(${to.x - from.x}px, ${to.y - from.y + this.#shift}px, 0) scale(${sx}, ${sy})`;
      // Keep the paper's padding fixed. Scale the image about its centre
      // to compensate the border without relaying out or resizing the bitmap.
      if (corner * Math.abs(s / tile.scale - 1) > 0.25) {
        tile.scale = s;
        const inset = e0 * (1 - 1 / s);
        const x = 1 + inset / from.w, y = 1 + inset / from.h;
        tile.cover.style.scale = `${x} ${y}`;
        tile.paper.style.borderRadius = `${corner / s}px`;
        tile.cover.style.borderRadius = `${(corner - bd) / (s * x)}px / ${(corner - bd) / (s * y)}px`;
      }
    }
    this.#prune();
  }

  #prune(all = false): void {
    for (const [card, tile] of this.#touched) {
      if (tile.visible && !all) {
        tile.visible = false;
        continue;
      }
      card.style.transform = "";
      card.style.transformOrigin = "";
      card.style.willChange = "";
      tile.paper.style.borderRadius = "";
      tile.cover.style.borderRadius = "";
      tile.cover.style.scale = "";
      this.#touched.delete(card);
    }
  }

  #clear(): void {
    this.#prune(true);
    this.#releaseCovers();
    this.#grid.classList.remove("zoomable");
  }
}

const PETAL_VALLEY = 1 - 0.035;
const petals = Array.from({ length: 96 }, (_, i) => {
  const a = (Math.PI * i) / 48;
  const r = 1 + 0.035 * Math.cos(24 * a);
  return { x: Math.cos(a) * r, y: Math.sin(a) * r };
});

/** Exact radius needed so the deepest scalloped valley clears all four viewport corners. */
export function waveMaxRadius(origin: Point, width: number, height: number): number {
  const farX = Math.max(origin.x, width - origin.x, 0);
  const farY = Math.max(origin.y, height - origin.y, 0);
  return Math.hypot(farX, farY) / PETAL_VALLEY + 4;
}

/** Monotonic cubic-bezier(x1, y1, x2, y2) evaluator matching CSS timing functions. */
export function cubicBezier(x1: number, y1: number, x2: number, y2: number): (t: number) => number {
  const cx = 3 * x1,
    bx = 3 * (x2 - x1) - cx,
    ax = 1 - cx - bx;
  const cy = 3 * y1,
    by = 3 * (y2 - y1) - cy,
    ay = 1 - cy - by;
  const sampleX = (u: number) => ((ax * u + bx) * u + cx) * u;
  const sampleDX = (u: number) => (3 * ax * u + 2 * bx) * u + cx;
  const sampleY = (u: number) => ((ay * u + by) * u + cy) * u;
  return (t: number) => {
    if (t <= 0) return 0;
    if (t >= 1) return 1;
    let u = t;
    for (let i = 0; i < 6; i++) {
      const err = sampleX(u) - t;
      if (Math.abs(err) < 1e-6) break;
      const d = sampleDX(u);
      if (Math.abs(d) < 1e-6) break;
      u -= err / d;
    }
    if (u < 0 || u > 1 || Math.abs(sampleX(u) - t) > 1e-4) {
      let lo = 0,
        hi = 1;
      u = t;
      for (let i = 0; i < 14; i++) {
        const x = sampleX(u);
        if (Math.abs(x - t) < 1e-6) break;
        if (x < t) lo = u;
        else hi = u;
        u = (lo + hi) * 0.5;
      }
    }
    return sampleY(u);
  };
}

export const waveEase = cubicBezier(0.38, 0.06, 0.4, 1);

export type CurtainSnapshot = {
  sky: readonly [string, string];
  paper?: CanvasImageSource | null;
  tileHeight: number;
  /** Viewport-space Y in `(-tileHeight, 0]` where the first motif repeat begins. */
  offsetY: number;
  ground?: { img: CanvasImageSource; ratio: number } | null;
};

function paintLayerSky(ctx: CanvasRenderingContext2D, width: number, height: number, sky: readonly [string, string]) {
  const grad = ctx.createLinearGradient(0, 0, 0, height);
  grad.addColorStop(0, sky[0]);
  grad.addColorStop(1, sky[1]);
  ctx.fillStyle = grad;
  ctx.fillRect(0, 0, width, height);
}

function paintLayerPaper(
  ctx: CanvasRenderingContext2D,
  width: number,
  height: number,
  paper: CanvasImageSource | null | undefined,
  tileHeight: number,
  offsetY: number,
) {
  if (!paper || !(tileHeight > 0)) return;
  for (let y = offsetY; y < height; y += tileHeight) {
    ctx.drawImage(paper, 0, y, width, tileHeight);
  }
}

function paintLayerGround(
  ctx: CanvasRenderingContext2D,
  width: number,
  height: number,
  ground: { img: CanvasImageSource; ratio: number } | null | undefined,
) {
  if (!ground || !(ground.ratio > 0)) return;
  const gh = width / ground.ratio;
  ctx.drawImage(ground.img, 0, height - gh, width, gh);
}

/**
 * Captures the outgoing backdrop onto `curtain`. When `underExisting` is true
 * (a rapid second tap while a previous wave is still half-open), fills only
 * the already-cut inner hole using reverse `destination-over` order so the
 * interrupted wave freezes seamlessly into the new snapshot.
 */
export function captureCurtain(
  ctx: CanvasRenderingContext2D,
  width: number,
  height: number,
  snapshot: CurtainSnapshot,
  underExisting: boolean,
): void {
  if (underExisting) {
    ctx.globalCompositeOperation = "destination-over";
    paintLayerGround(ctx, width, height, snapshot.ground);
    paintLayerPaper(ctx, width, height, snapshot.paper, snapshot.tileHeight, snapshot.offsetY);
    paintLayerSky(ctx, width, height, snapshot.sky);
  } else {
    ctx.globalCompositeOperation = "source-over";
    paintLayerSky(ctx, width, height, snapshot.sky);
    paintLayerPaper(ctx, width, height, snapshot.paper, snapshot.tileHeight, snapshot.offsetY);
    paintLayerGround(ctx, width, height, snapshot.ground);
  }
}

function fillWavePath(ctx: CanvasRenderingContext2D, ox: number, oy: number, radius: number): void {
  if (radius <= 0) return;
  ctx.beginPath();
  for (let i = 0; i < petals.length; i++) {
    const p = petals[i]!;
    const x = ox + radius * p.x;
    const y = oy + radius * p.y;
    if (i === 0) ctx.moveTo(x, y);
    else ctx.lineTo(x, y);
  }
  ctx.closePath();
  ctx.fill();
}

const WAVE_DURATION = 920;

/**
 * Reveals the new backdrop through a viewport-sized 2D canvas curtain with
 * explicit DPR scaling (bypassing Blink's `CompositeClipPathAnimation` zoom
 * bugs and full-sheet mask allocations), accompanied by radial sticker
 * bounces and flying motif cutouts.
 */
export function spread(
  curtain: HTMLCanvasElement,
  shelf: HTMLElement,
  board: HTMLElement,
  burst: HTMLElement,
  snapshot: CurtainSnapshot,
  interrupted: boolean,
  rimColor: string,
  source: Point,
  motif: string,
  small: boolean,
  serial: number,
  layout: Layout,
) {
  const animations: Animation[] = [];
  const shelfRect = shelf.getBoundingClientRect();
  const viewport = burst.getBoundingClientRect();
  const grid = board.getBoundingClientRect();
  const width = Math.max(1, shelf.clientWidth);
  const height = Math.max(1, shelf.clientHeight);
  const dpr = Math.min(window.devicePixelRatio || 1, 2);
  const targetW = Math.round(width * dpr);
  const targetH = Math.round(height * dpr);

  const canReuseBuffer = interrupted && curtain.width === targetW && curtain.height === targetH;
  if (!canReuseBuffer) {
    curtain.width = targetW;
    curtain.height = targetH;
  }
  const ctx = curtain.getContext("2d");
  const origin = { x: source.x - shelfRect.left, y: source.y - shelfRect.top };
  const maxRadius = waveMaxRadius(origin, width, height);
  const rim = small ? 12 : 20;

  let waveFrame = 0;
  let resolveDone!: () => void;
  const finished = new Promise<void>((resolve) => {
    resolveDone = resolve;
  });

  if (ctx) {
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    captureCurtain(ctx, width, height, snapshot, canReuseBuffer);
    const start = performance.now();
    const step = (now: number) => {
      const progress = Math.min(1, Math.max(0, (now - start) / WAVE_DURATION));
      const r = waveEase(progress) * maxRadius;
      ctx.globalCompositeOperation = "source-over";
      ctx.fillStyle = rimColor;
      fillWavePath(ctx, origin.x, origin.y, r + rim);
      ctx.globalCompositeOperation = "destination-out";
      fillWavePath(ctx, origin.x, origin.y, r);
      if (progress < 1) {
        waveFrame = requestAnimationFrame(step);
      } else {
        waveFrame = 0;
        curtain.width = 0;
        curtain.height = 0;
        resolveDone();
      }
    };
    waveFrame = requestAnimationFrame(step);
  } else {
    curtain.width = 0;
    curtain.height = 0;
    resolveDone();
  }

  // Keep the same wave timing without forcing style and layout on each card.
  const range = rowRange(layout, viewport.top - grid.top, viewport.bottom - grid.top);
  for (let i = range.start; i < range.end; i++) {
    const p = layout.positions[i]!;
    const top = grid.top + p.y,
      h = p.h + 2 * layout.border;
    if (top + h < viewport.top || top > viewport.bottom) continue;
    const tile = board.children[i];
    if (!tile) continue;
    const distance = Math.hypot(
      grid.left + p.x + p.w / 2 + layout.border - source.x,
      top + h / 2 - source.y,
    );
    const delay = Math.min(620, 90 + distance * (small ? 0.62 : 0.42));
    animations.push(
      tile.animate(
        [
          { scale: 1, rotate: "0deg" },
          { offset: 0.38, scale: 1.055, rotate: "-1.4deg" },
          { offset: 0.7, scale: 0.988, rotate: ".5deg" },
          { scale: 1, rotate: "0deg" },
        ],
        { duration: 460, delay, easing: "cubic-bezier(.3,.7,.4,1)" },
      ),
    );
  }
  shelf.querySelectorAll(".cats i").forEach((cat, i) => {
    animations.push(
      cat.animate(
        { translate: ["0 64px", "0 0"] },
        {
          duration: 500,
          delay: 420 + Math.min(9, i) * 70,
          fill: "backwards",
          composite: "add",
          easing: EASE.pop,
        },
      ),
    );
  });
  const count = small ? 9 : 14;
  burst.style.setProperty("--motif", motif);
  const frag = document.createDocumentFragment();
  const bits: { bit: HTMLElement; x: number; y: number; rot: number; duration: number; delay: number }[] = [];
  for (let k = 0; k < count; k++) {
    const random = (salt: number) => variation(`bit${serial}-${k}`, salt);
    const angle = ((k + random(1) * 0.7) / count) * Math.PI * 2;
    const distance = small ? 170 + random(2) * 260 : 330 + random(2) * 520;
    const size = small ? 30 + random(3) * 18 : 46 + random(3) * 30;
    const bit = document.createElement("i");
    Object.assign(bit.style, {
      position: "absolute",
      opacity: "0",
      width: size + "px",
      height: size + "px",
      left: source.x - viewport.left - size / 2 + "px",
      top: source.y - viewport.top - size / 2 + "px",
      background: "var(--motif) center/contain no-repeat",
    });
    frag.append(bit);
    bits.push({
      bit,
      x: Math.cos(angle) * distance,
      y: Math.sin(angle) * distance + 46,
      rot: (random(4) - 0.5) * 300,
      duration: 850 + random(5) * 350,
      delay: random(6) * 90,
    });
  }
  burst.append(frag);
  for (const { bit, x, y, rot, duration, delay } of bits) {
    animations.push(
      bit.animate(
        [
          { opacity: 0, transform: "translate(0,0) rotate(0deg) scale(.2)" },
          { opacity: 1, offset: 0.14 },
          { opacity: 1, offset: 0.62 },
          { opacity: 0, transform: `translate(${x}px,${y}px) rotate(${rot}deg) scale(1)` },
        ],
        { duration, delay, easing: "cubic-bezier(.15,.6,.4,1)" },
      ),
    );
  }
  function clear(releaseBuffer = true) {
    if (waveFrame) {
      cancelAnimationFrame(waveFrame);
      waveFrame = 0;
      resolveDone();
    }
    if (releaseBuffer) {
      curtain.width = 0;
      curtain.height = 0;
    }
    for (const a of animations) a.cancel();
    burst.replaceChildren();
    burst.style.removeProperty("--motif");
  }
  return { finished, clear, isWaveActive: () => waveFrame !== 0 };
}
