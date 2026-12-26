import { flushSync } from "svelte";
import { SvelteSet } from "svelte/reactivity";
import { cardFor, columnChoices, columnsFor } from "./arrange";
import { PinchLayout } from "./pinch-layout";
import { appearance, prefs, savePrefs } from "./prefs.svelte";
import { resize } from "./reflow";

type Point = { x: number; y: number };

/** The covers known to be wide, kept so that a library shown again has its rows at once. */
const wideCovers = new SvelteSet<string>();

/**
 * Cover size of one library grid. The grid fills its width with whole
 * columns of at least `prefs[key]` px; the slider, ⌘± and the 排列 sheet step
 * the column count. A pinch shifts through the counts like gears
 * (pinch-layout.ts) and keeps the one it rests on.
 */
export class CardSize {
  #key: "cardWide" | "cardPhone";
  #min: number;
  #max: number;
  /** The pinch in progress, until it rests. */
  #pinch: PinchLayout | null = null;
  #pendingWide = new Map<string, boolean>();
  #wideFrame = 0;

  /** Content width of the grid, bound by the page. */
  width = $state(0);
  grid = $state<HTMLElement>();
  scroller = $state<HTMLElement>();
  readonly wide = wideCovers;

  /** The image may change when a game is linked to a different entry. */
  measureCover = (url: string, ratio: number) => {
    const isWide = ratio >= 1.3;
    if (this.wide.has(url) === isWide && !this.#pendingWide.has(url)) return;
    this.#pendingWide.set(url, isWide);
    if (typeof requestAnimationFrame === "undefined") {
      this.#flushWide();
      return;
    }
    if (!this.#pinch && !this.#wideFrame) {
      this.#wideFrame = requestAnimationFrame(() => this.#flushWide());
    }
  };

  #flushWide(): void {
    if (this.#wideFrame) cancelAnimationFrame(this.#wideFrame);
    this.#wideFrame = 0;
    // The spring interpolates a snapshot of the row packing. A newly
    // decoded landscape cover must not move those rows mid-gesture.
    if (this.#pinch || !this.#pendingWide.size) return;
    for (const [url, isWide] of this.#pendingWide) {
      if (isWide) {
        if (!this.wide.has(url)) this.wide.add(url);
      } else if (this.wide.has(url)) {
        this.wide.delete(url);
      }
    }
    this.#pendingWide.clear();
  }

  get gap(): number {
    return this.#key === "cardPhone" ? appearance.skin.phoneGap : appearance.skin.gridGap;
  }

  get height(): string {
    const width = (this.width + this.gap) / this.columns - this.gap;
    return this.width ? Math.round((width * 7) / 5) + "px" : "auto";
  }

  // Two 13px lines can fit roughly ten CJK characters at this width.
  // Cover-only mode keeps the full range of smaller sizes.
  get minimum(): number {
    return this.#key === "cardPhone" && prefs.cardText !== "hidden" ? Math.max(this.#min, 72) : this.#min;
  }

  /** Column counts that fit, fewest first. */
  get choices(): number[] {
    return columnChoices(this.width, this.gap, this.minimum, this.#max);
  }

  get columns(): number {
    return columnsFor(this.width, Math.max(this.minimum, prefs[this.#key]), this.gap);
  }

  /** The grid's CSS columns track list. */
  get template(): string {
    return `repeat(${this.columns}, minmax(0, 1fr))`;
  }

  constructor(key: "cardWide" | "cardPhone", min: number, max: number) {
    this.#key = key;
    this.#min = min;
    this.#max = max;
  }

  /** Shows `columns` (kept within the choices), animating from the current layout. */
  set(columns: number, at?: Point): void {
    const { grid, scroller, choices } = this;
    const target = Math.min(Math.max(columns, choices[0] ?? columns), choices.at(-1) ?? columns);
    if (!grid || !scroller || this.#pinch || target === this.columns) return;
    void resize(grid, scroller, () => this.#apply(target), at);
  }

  pinch(scale: number, at: Point): void {
    const { grid, scroller } = this;
    if (!grid || !scroller || !grid.children.length) return;
    this.#pinch ??= new PinchLayout(grid, scroller, this.columns, this.choices, (columns, anchorIndex, clear) => {
      this.#pinch = null;
      const anchor = grid.children[anchorIndex] as HTMLElement | undefined;
      const topBefore = anchor?.getBoundingClientRect().top ?? 0;
      clear();
      this.#flushWide();
      this.#apply(columns);
      flushSync();
      if (anchor) {
        scroller.scrollTop += anchor.getBoundingClientRect().top - topBefore;
      }
    });
    this.#pinch.pull(scale, at);
  }

  pinchEnd(): void {
    this.#pinch?.release();
  }

  cancelPinch(): void {
    if (!this.#pinch) return;
    this.#pinch.cancel();
    this.#pinch = null;
    this.#flushWide();
  }

  #apply(columns: number) {
    if (columns === this.columns) return;
    prefs[this.#key] = cardFor(columns, this.width, this.gap);
    savePrefs();
  }
}
