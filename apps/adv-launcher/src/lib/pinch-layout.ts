import { coverSlots, type CoverSlot } from "./arrange";
import { holdCovers } from "./grid-zoom";
import { hapticTick } from "./host";
import { REFLOW, reducedMotion } from "./reflow";

type Point = { x: number; y: number };

/** The column-count spring: settles in about a quarter second, overshooting a few percent. */
const OMEGA = 22;
const ZETA = 0.72;
/** Within a count the covers follow this share of the pinch… */
const STICK = 0.25;
/** …and never drift more than this many columns from it, past the last count too. */
const REACH = 0.35;
/** How far past halfway the fingers go before the next count takes over. */
const HYSTERESIS = 0.08;
/** Cards this far off screen still move, so none pops in at an edge. */
const MARGIN = 360;

/**
 * A pinch over the library grid played with transforms alone. The column
 * count is a spring the fingers pull, held near whole counts and clicking
 * from one to the next with a haptic tick; every card sits where it would be
 * at that fractional count, between its slots in the two counts around it.
 * The page lays nothing out until the spring rests on a whole count, which
 * `onrest` then applies with the cards already in place.
 *
 * Cards scale as one with their top-left corner fixed; the grid has class
 * `pinching` meanwhile, so the page can fade the titles, which would
 * overlap. Cards below the first are placed by the column width, the cover
 * ratio and the caption height measured at the start, so all rows match.
 */
export class PinchLayout {
  #grid: HTMLElement;
  #scroller: HTMLElement;
  #cards: HTMLElement[];
  #lo: number;
  #hi: number;
  #onrest: (columns: number, anchorIndex: number, clear: () => void) => void;

  /** Layout measured at the start: count, column width, gaps, cover ratio, caption height. */
  #n0: number;
  #wide: boolean[];
  // Each span stays in row order even when single covers fill earlier holes.
  #groups: number[][] = [[], []];
  #layouts = new Map<number, CoverSlot[]>();
  #width: number;
  #gap: number;
  #rowGap: number;
  #ratio: number;
  #caption: number;
  #radius: number;
  /** Screen corner of the first card, the origin of every slot. */
  #left: number;
  #top: number;
  #top0: number;
  #scroll0: number;
  #view: { top: number; bottom: number };
  #reduced: boolean;
  /** How far the list could scroll at the start (below zero when it was short), and the grid's height then. */
  #room: number;
  #tall: number;

  /** The spring: fractional column count and its speed per second. */
  #c: number;
  #v = 0;
  #target: number;
  /** The whole count the fingers chose. */
  #gear: number;
  /** Vertical shift that keeps the point under the fingers in place. */
  #shift = 0;
  #held = false;
  /** Per gesture: the column width when it began, and the point it pinches about. */
  #from = 0;
  #at: Point = { x: 0, y: 0 };
  #anchor = { index: 0, along: 0 };
  #frame = 0;
  #then = 0;
  #touched = new Map<HTMLElement, { sx: number; sy: number }>();
  #releaseCovers: () => void;

  constructor(
    grid: HTMLElement, scroller: HTMLElement, columns: number, choices: number[],
    onrest: (columns: number, anchorIndex: number, clear: () => void) => void,
  ) {
    this.#grid = grid;
    this.#scroller = scroller;
    this.#releaseCovers = holdCovers(scroller);
    this.#cards = [...grid.children] as HTMLElement[];
    this.#lo = choices[0] ?? columns;
    this.#hi = choices.at(-1) ?? columns;
    this.#onrest = onrest;
    for (const animation of grid.getAnimations({ subtree: true })) if (animation.id === REFLOW) animation.cancel();
    const style = getComputedStyle(grid);
    const first = this.#cards[0]!;
    const firstCover = first.firstElementChild as HTMLElement;
    const card = first.getBoundingClientRect();
    // A selected floating cover is lifted and scaled independently.
    const coverHeight = firstCover.offsetHeight;
    this.#n0 = columns;
    this.#wide = this.#cards.map((el, i) => {
      const wide = el.hasAttribute("data-wide");
      this.#groups[wide ? 1 : 0]!.push(i);
      return wide;
    });
    this.#gap = parseFloat(style.columnGap) || 0;
    this.#rowGap = parseFloat(style.rowGap) || 0;
    this.#width = grid.getBoundingClientRect().width;
    this.#ratio = coverHeight / this.#column(columns);
    this.#caption = card.height - coverHeight;
    this.#radius = parseFloat(getComputedStyle(firstCover).borderTopLeftRadius) || 0;
    this.#reduced = reducedMotion();
    this.#left = card.left;
    this.#top = this.#top0 = card.top;
    const view = scroller.getBoundingClientRect();
    this.#view = { top: view.top, bottom: view.bottom };
    this.#scroll0 = scroller.scrollTop;
    const foot = grid.getBoundingClientRect().bottom - view.top + this.#scroll0 + parseFloat(getComputedStyle(scroller).paddingBottom);
    this.#room = foot - scroller.clientHeight;
    this.#c = this.#target = this.#gear = columns;
    this.#tall = this.#bottom(columns);
    grid.classList.add("pinching");
  }

  /** The fingers pinched to `scale` since this gesture began, about `at`. */
  pull(scale: number, at: Point): void {
    if (!this.#held) this.#grab(at);
    const width = this.#from * scale;
    const wanted = (this.#width + this.#gap) / (width + this.#gap);
    if (Math.abs(wanted - this.#gear) > 0.5 + HYSTERESIS) {
      const gear = Math.min(Math.max(Math.round(wanted), this.#lo), this.#hi);
      if (gear !== this.#gear) {
        this.#gear = gear;
        hapticTick();
      }
    }
    this.#target = this.#gear + REACH * Math.tanh((STICK * (wanted - this.#gear)) / REACH);
    this.#run();
  }

  /** The fingers lifted: the spring settles on the chosen count, then it is applied. */
  release(): void {
    this.#held = false;
    this.#target = this.#gear;
    this.#run();
  }

  /** Aborts an in-flight pinch and restores the cards without applying a layout change. */
  cancel(): void {
    if (this.#frame) {
      cancelAnimationFrame(this.#frame);
      this.#frame = 0;
    }
    this.#clear();
  }

  /** A new gesture, maybe while the last one still settles: it starts from what is on screen. */
  #grab(at: Point) {
    this.#held = true;
    this.#top = this.#top0 - (this.#scroller.scrollTop - this.#scroll0);
    this.#from = this.#column(this.#c);
    this.#at = at;
    // The card nearest the fingers, and how far down it they are, stays under them.
    const index = this.#nearest(at);
    const top = this.#top + this.#place(index, this.#c).y + this.#shift;
    this.#anchor = { index, along: (at.y - top) / this.#height(this.#column(this.#c)) };
  }

  #run() {
    if (this.#frame) return;
    this.#then = performance.now();
    this.#frame = requestAnimationFrame(this.#tick);
  }

  #tick = (now: number) => {
    this.#frame = 0;
    const dt = Math.max(0, Math.min((now - this.#then) / 1000, 1 / 30));
    this.#then = now;
    if (this.#reduced) {
      [this.#c, this.#v] = [this.#target, 0];
    } else {
      this.#v += (OMEGA * OMEGA * (this.#target - this.#c) - 2 * ZETA * OMEGA * this.#v) * dt;
      this.#c += this.#v * dt;
    }
    const converged = Math.abs(this.#c - this.#target) < 0.002 && Math.abs(this.#v) < 0.02;
    if (converged) {
      this.#c = this.#target;
      this.#v = 0;
    }
    this.#render();
    if (converged) {
      if (!this.#held) this.#onrest(this.#gear, this.#anchor.index, () => this.#clear());
    } else {
      this.#frame = requestAnimationFrame(this.#tick);
    }
  };

  #render() {
    const scroll = this.#scroller.scrollTop;
    this.#top = this.#top0 - (scroll - this.#scroll0);
    const c = this.#c;
    const anchor = this.#place(this.#anchor.index, c);
    const keep = this.#at.y - this.#top - anchor.y - this.#anchor.along * this.#height(anchor.w);
    // Shown as the list could scroll at this count: the grid's top never comes
    // below the top of the list, nor its foot above the bottom, so laying the
    // count out at the end needs no scroll the list cannot make.
    const room = Math.max(0, this.#room - (this.#tall - this.#bottom(c)));
    this.#shift = Math.min(Math.max(keep, scroll - room), scroll);
    const view = this.#view;
    // The cards on screen now or at the start, and those between.
    for (const group of this.#groups) {
      const first = Math.min(this.#firstBelow(group, view.top - MARGIN, c), this.#firstBelow(group, view.top - MARGIN, this.#n0, 0));
      const last = Math.max(this.#lastAbove(group, view.bottom + MARGIN, c), this.#lastAbove(group, view.bottom + MARGIN, this.#n0, 0));
      for (let j = first; j <= last; j++) {
        const i = group[j]!;
        const card = this.#cards[i]!;
        const from = this.#slot(i, this.#n0);
        const to = this.#place(i, c);
        let painted = this.#touched.get(card);
        if (!painted) {
          painted = { sx: 1, sy: 1 };
          this.#touched.set(card, painted);
          card.style.transformOrigin = "0 0";
          card.style.willChange = "transform";
        }
        const sx = to.width / from.width;
        const sy = to.w / from.w;
        card.style.transform = `translate3d(${to.x - from.x}px, ${to.y - from.y + this.#shift}px, 0) scale(${sx}, ${sy})`;
        // Repainting a clipped cover and its shadow for a subpixel change
        // defeats layer reuse. Bound the on-screen error to a quarter pixel.
        if (this.#radius * Math.max(Math.abs(sx / painted.sx - 1), Math.abs(sy / painted.sy - 1)) > 0.25) {
          painted.sx = sx;
          painted.sy = sy;
          const cover = card.firstElementChild as HTMLElement | null;
          if (cover) cover.style.borderRadius = `${this.#radius / sx}px / ${this.#radius / sy}px`;
        }
      }
    }
  }

  #clear() {
    for (const card of this.#touched.keys()) {
      card.style.transform = "";
      card.style.transformOrigin = "";
      card.style.willChange = "";
      const cover = card.firstElementChild as HTMLElement | null;
      if (cover) cover.style.borderRadius = "";
    }
    this.#touched.clear();
    this.#releaseCovers();
    this.#grid.classList.remove("pinching");
  }

  /** The grid's height at fractional count `c`: the foot of its last card. */
  #bottom(c: number): number {
    let bottom = 0;
    for (const group of this.#groups) {
      if (!group.length) continue;
      const last = this.#place(group.at(-1)!, c);
      bottom = Math.max(bottom, last.y + this.#height(last.w));
    }
    return bottom;
  }

  #column(n: number): number {
    return (this.#width - this.#gap * (n - 1)) / n;
  }

  #height(column: number): number {
    return column * this.#ratio + this.#caption;
  }

  /** Card `i` in whole count `n`, relative to the first card. */
  #slot(i: number, n: number) {
    const w = this.#column(n);
    let layout = this.#layouts.get(n);
    if (!layout) {
      layout = coverSlots(this.#wide, n);
      this.#layouts.set(n, layout);
    }
    const { column, row, span } = layout[i]!;
    return {
      x: column * (w + this.#gap),
      y: row * (this.#height(w) + this.#rowGap),
      w, width: span * w + (span - 1) * this.#gap,
    };
  }

  /** Card `i` at fractional count `c`: between its slots in the counts around it (beyond them past the ends). */
  #place(i: number, c: number) {
    const n = Math.max(1, Math.floor(c));
    const f = c - n;
    const a = this.#slot(i, n);
    const b = this.#slot(i, n + 1);
    return {
      x: a.x + (b.x - a.x) * f,
      y: a.y + (b.y - a.y) * f,
      w: a.w + (b.w - a.w) * f,
      width: a.width + (b.width - a.width) * f,
    };
  }

  /** The card nearest a point on screen at the current count. */
  #nearest(at: Point): number {
    const c = this.#c;
    const x = at.x - this.#left;
    const y = at.y - this.#top - this.#shift;
    const reach = this.#height(this.#column(c)) + this.#rowGap;
    let best = 0;
    let distance = Infinity;
    for (const group of this.#groups) {
      const last = this.#lastAbove(group, at.y + reach, c);
      for (let j = this.#firstBelow(group, at.y - reach, c); j <= last; j++) {
        const i = group[j]!;
        const p = this.#place(i, c);
        const d = Math.hypot(Math.max(p.x - x, 0, x - p.x - p.width), Math.max(p.y - y, 0, y - p.y - this.#height(p.w)));
        if (d < distance) [best, distance] = [i, d];
      }
    }
    return best;
  }

  /** The first card whose bottom is below `y` on screen (cards go down with their index). */
  #firstBelow(group: number[], y: number, c: number, shift = this.#shift): number {
    let [lo, hi] = [0, group.length];
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      const p = this.#place(group[mid]!, c);
      if (this.#top + p.y + shift + this.#height(p.w) < y) lo = mid + 1;
      else hi = mid;
    }
    return lo;
  }

  /** The last card whose top is above `y` on screen. */
  #lastAbove(group: number[], y: number, c: number, shift = this.#shift): number {
    let [lo, hi] = [0, group.length];
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (this.#top + this.#place(group[mid]!, c).y + shift < y) lo = mid + 1;
      else hi = mid;
    }
    return lo - 1;
  }
}
