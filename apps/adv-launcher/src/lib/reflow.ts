import { tick } from "svelte";
import type { LibraryFilter } from "./types";

// FLIP for the library grid: measure the cards, change the layout, then play
// each card from where it was. Measurements include running animations, so a
// change in the middle of one continues from what is on screen.

const EASE = "cubic-bezier(0.2, 0.8, 0.2, 1)";
/** The id of the animations played here. */
export const REFLOW = "reflow";

/** Each card's rect on screen and its layout box in the grid. */
export type Snapshot = Map<Element, { rect: DOMRect; cover: DOMRect; x: number; y: number; w: number }>;

export function measure(grid: HTMLElement): Snapshot {
  const snapshot: Snapshot = new Map();
  for (const card of grid.children as unknown as HTMLElement[]) {
    snapshot.set(card, {
      rect: card.getBoundingClientRect(),
      cover: (card.firstElementChild ?? card).getBoundingClientRect(),
      x: card.offsetLeft, y: card.offsetTop, w: card.offsetWidth,
    });
  }
  return snapshot;
}

export function reducedMotion(): boolean {
  return matchMedia("(prefers-reduced-motion: reduce)").matches;
}

/** Fade in new filter results without blocking the toolbar or resetting the grid. */
export function fadeOnFilter(grid: HTMLElement, filter: LibraryFilter | null) {
  let fade: Animation | undefined;
  return {
    update(next: LibraryFilter | null) {
      fade?.cancel();
      if (filter && next && next !== filter && !reducedMotion()) {
        fade = grid.animate({ opacity: [0.55, 1] }, { duration: 180, easing: "ease-out" });
      }
      filter = next;
    },
    destroy() { fade?.cancel(); },
  };
}

const reflowing = (card: Element) => card.getAnimations({ subtree: true }).filter((a) => a.id === REFLOW);

/**
 * Animates the cards of `grid` from their rects in `before` to their places
 * now, except `skip` (a card the pointer holds). A card still animating to
 * an unchanged place keeps its animation, so its speed never jumps. A card
 * whose width changed scales its cover (the first child) and moves its
 * captions with the cover's foot, so text never stretches. Cards off screen
 * before and after jump.
 */
export function play(grid: HTMLElement, before: Snapshot, { skip = null as Element | null, duration = 260 } = {}): void {
  const motion = !reducedMotion();
  const view = { top: -200, bottom: innerHeight + 200 };
  const seen = (r: DOMRect) => r.bottom > view.top && r.top < view.bottom;
  // Layout reads first, then cancels, then rect reads: one layout pass.
  const cards = ([...grid.children] as HTMLElement[]).flatMap((card) => {
    const from = before.get(card);
    if (!from || card === skip) return [];
    const placed = from.x === card.offsetLeft && from.y === card.offsetTop && from.w === card.offsetWidth;
    const running = reflowing(card);
    if (placed && running.length) return [];
    return [{ card, from: from.rect, art: from.cover, running }];
  });
  for (const { running } of cards) for (const animation of running) animation.cancel();
  if (!motion) return;
  const options = { duration, easing: EASE, id: REFLOW };
  const visible = cards.flatMap(({ card, from, art }) => {
    const to = card.getBoundingClientRect();
    if (!seen(from) && !seen(to)) return [];
    const [cover, ...captions] = card.children as unknown as HTMLElement[];
    const target = cover?.getBoundingClientRect() ?? to;
    return [{ card, from, art, to, cover, captions, target }];
  });
  for (const { card, from, art, to, cover, captions, target } of visible) {
    const dx = from.left - to.left;
    const dy = from.top - to.top;
    // A double cover includes the gap. At one column it loses its span
    // entirely, so a width change cannot predict the vertical scale.
    if (!target.width || !target.height) continue;
    const scaleX = art.width / target.width;
    const scaleY = art.height / target.height;
    const resized = Math.abs(scaleX - 1) > 0.002 || Math.abs(scaleY - 1) > 0.002;
    if (Math.abs(dx) < 0.5 && Math.abs(dy) < 0.5 && !resized) continue;
    card.animate([{ transform: `translate(${dx}px, ${dy}px)` }, { transform: "none" }], options);
    if (!resized || !cover) continue;
    // A static origin: an animated one would keep the animation off the compositor.
    cover.style.transformOrigin = "0 0";
    cover.animate([{ transform: `scale(${scaleX}, ${scaleY})` }, { transform: "none" }], options);
    const foot = art.height - target.height;
    for (const caption of captions) caption.animate([{ transform: `translateY(${foot}px)` }, { transform: "none" }], options);
  }
}

/** The visible grid starts below any controls floating over the scrollport. */
export function gridViewport(scroller: HTMLElement) {
  const { left, top, bottom } = scroller.getBoundingClientRect();
  const inset = parseFloat(getComputedStyle(scroller).scrollPaddingTop) || 0;
  return { left, top: top + inset, bottom };
}

/** The card nearest the point (default: the top-left of the visible grid), for keeping it in place. */
export function anchorAt(grid: HTMLElement, scroller: HTMLElement, point?: { x: number; y: number }): HTMLElement | null {
  const view = gridViewport(scroller);
  const x = point?.x ?? view.left;
  const y = point?.y ?? view.top;
  let best: HTMLElement | null = null;
  let distance = Infinity;
  for (const card of grid.children as unknown as HTMLElement[]) {
    const r = card.getBoundingClientRect();
    if (r.bottom < view.top || r.top > view.bottom) continue;
    const d = Math.hypot(Math.max(r.left - x, 0, x - r.right), Math.max(r.top - y, 0, y - r.bottom));
    if (d < distance) [best, distance] = [card, d];
  }
  return best;
}

/**
 * Applies a change of card size (`apply`), keeping the card nearest `point`
 * where it is on screen, and animates the grid into the new layout.
 */
export async function resize(grid: HTMLElement, scroller: HTMLElement, apply: () => void, point?: { x: number; y: number }): Promise<void> {
  const anchor = anchorAt(grid, scroller, point);
  const top = anchor ? anchor.getBoundingClientRect().top : 0;
  const before = measure(grid);
  apply();
  await tick();
  // The anchor's layout top goes where it was seen.
  if (anchor) scroller.scrollTop += anchor.offsetTop + grid.getBoundingClientRect().top - top;
  play(grid, before, { duration: 320 });
}

// Limit the observer to the control's resting bounds, so its lift cannot
// retrigger the transition. The control and scroller share an offset parent.
export function watchOverlap(control: HTMLElement, scroller: HTMLElement, art: Element, set: (over: boolean) => void) {
  let observer: IntersectionObserver | undefined;
  const resize = new ResizeObserver(() => {
    const top = control.offsetTop - scroller.offsetTop;
    const left = control.offsetLeft - scroller.offsetLeft;
    const bottom = scroller.clientHeight - top - control.offsetHeight;
    const right = scroller.clientWidth - left - control.offsetWidth;
    const rootMargin = [top, right, bottom, left].map((n) => -Math.max(0, n) + "px").join(" ");
    observer?.disconnect();
    observer = new IntersectionObserver(([entry]) => set(!!entry?.isIntersecting), { root: scroller, rootMargin });
    observer.observe(art);
  });
  resize.observe(scroller);
  resize.observe(control);
  return () => {
    resize.disconnect();
    observer?.disconnect();
    set(false);
  };
}
