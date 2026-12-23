import { tick } from "svelte";
import { EASE, MOTION } from "./motion";
import type { LibraryFilter } from "./types";

// FLIP for the library grid: measure the cards, change the layout, then play
// each card from where it was. Measurements include running animations, so a
// change in the middle of one continues from what is on screen.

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

const FILTER_ORDER: Record<LibraryFilter, number> = {
  all: 0,
  recent: 1,
  favorite: 2,
  unstarted: 3,
};

export interface FilterTransition {
  filter: LibraryFilter | null;
  axis?: "x" | "y";
}

/**
 * Play a compositor-only directional fade and gentle slide whenever the active
 * library filter changes, matching the navigation bar's axis.
 */
export function fadeOnFilter(node: HTMLElement, param: LibraryFilter | FilterTransition | null) {
  let anim: Animation | undefined;
  let current = typeof param === "string" || param === null ? param : param.filter;
  return {
    update(nextParam: LibraryFilter | FilterTransition | null) {
      const next = typeof nextParam === "string" || nextParam === null ? nextParam : nextParam.filter;
      const axis = nextParam && typeof nextParam === "object" ? (nextParam.axis ?? "x") : "x";
      if (current && next && next !== current) {
        anim?.cancel();
        if (!reducedMotion()) {
          const dir = Math.sign(FILTER_ORDER[next] - FILTER_ORDER[current]) || 1;
          const shift = axis === "y" ? `translate3d(0, ${dir * 12}px, 0)` : `translate3d(${dir * 16}px, 0, 0)`;
          anim = node.animate(
            [
              { opacity: 0, transform: shift },
              { opacity: 1, transform: "translate3d(0, 0, 0)" },
            ],
            { duration: 240, easing: EASE.glide },
          );
        }
      }
      current = next;
    },
    destroy() { anim?.cancel(); },
  };
}

// One animation query for the entire grid. A card, its cover and its
// captions share a reflow; leave unrelated hover and entrance effects alone.
function reflowing(grid: HTMLElement) {
  const result = new Map<Element, Animation[]>();
  for (const animation of grid.getAnimations({ subtree: true })) {
    if (animation.id !== REFLOW) continue;
    const target = (animation.effect as KeyframeEffect | null)?.target;
    const card = target?.closest("[data-id]");
    if (!card || card.parentElement !== grid) continue;
    const existing = result.get(card);
    if (existing) existing.push(animation);
    else result.set(card, [animation]);
  }
  return result;
}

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
  const running = reflowing(grid);
  const cards: { card: HTMLElement; from: DOMRect; art: DOMRect }[] = [];
  const cancel: Animation[] = [];
  for (const card of grid.children as unknown as HTMLElement[]) {
    const from = before.get(card);
    if (!from || card === skip) continue;
    const effects = running.get(card);
    if (effects) {
      if (from.x === card.offsetLeft && from.y === card.offsetTop && from.w === card.offsetWidth) continue;
      cancel.push(...effects);
    }
    if (motion) cards.push({ card, from: from.rect, art: from.cover });
  }
  for (const animation of cancel) animation.cancel();
  if (!motion) return;
  const options = { duration, easing: EASE.glide, id: REFLOW };
  // Read phase: measure all visible cards and origins before any style or animation writes.
  let coverRadius = -1;
  const moves: {
    card: HTMLElement;
    dx: number;
    dy: number;
    cover: HTMLElement | undefined;
    captions: HTMLElement[];
    resized: boolean;
    scaleX: number;
    scaleY: number;
    radius: number;
    foot: number;
    setOrigin: boolean;
  }[] = [];
  for (const { card, from, art } of cards) {
    const to = card.getBoundingClientRect();
    if (!seen(from) && !seen(to)) continue;
    const [cover, ...captions] = card.children as unknown as HTMLElement[];
    const target = cover?.getBoundingClientRect() ?? to;
    // A double cover includes the gap. At one column it loses its span
    // entirely, so a width change cannot predict the vertical scale.
    if (!target.width || !target.height) continue;
    const dx = from.left - to.left;
    const dy = from.top - to.top;
    const scaleX = art.width / target.width;
    const scaleY = art.height / target.height;
    const resized = Math.abs(scaleX - 1) > 0.002 || Math.abs(scaleY - 1) > 0.002;
    if (Math.abs(dx) < 0.5 && Math.abs(dy) < 0.5 && !resized) continue;
    let setOrigin = false;
    let radius = 0;
    if (resized && cover) {
      const inline = cover.style.transformOrigin;
      if (inline !== "0 0" && inline !== "0px 0px") {
        const computed = getComputedStyle(cover);
        setOrigin = computed.transformOrigin !== "0px 0px";
        if (coverRadius < 0) coverRadius = parseFloat(computed.borderTopLeftRadius) || 0;
      } else if (coverRadius < 0) {
        coverRadius = parseFloat(getComputedStyle(cover).borderTopLeftRadius) || 0;
      }
      radius = coverRadius;
    }
    moves.push({ card, dx, dy, cover, captions, resized, scaleX, scaleY, radius, foot: art.height - target.height, setOrigin });
  }
  // Write phase: apply transformOrigin and start animations.
  for (const { card, dx, dy, cover, captions, resized, scaleX, scaleY, radius, foot, setOrigin } of moves) {
    card.animate([{ transform: `translate3d(${dx}px, ${dy}px, 0)` }, { transform: "none" }], options);
    if (!resized || !cover) continue;
    // A static origin: an animated one would keep the animation off the compositor.
    if (setOrigin) cover.style.transformOrigin = "0 0";
    // `scale` leaves the resting transform of a lifted card alone. An additive
    // transform would too, but it runs off the compositor in Chromium: the cover
    // then lags behind its caption.
    cover.animate([{ scale: `${scaleX} ${scaleY}` }, { scale: "1 1" }], options);
    if (radius > 0) {
      cover.animate(
        [
          { borderRadius: `${radius / scaleX}px / ${radius / scaleY}px` },
          { borderRadius: `${radius}px` },
        ],
        options,
      );
    }
    for (const caption of captions) caption.animate([{ transform: `translate3d(0, ${foot}px, 0)` }, { transform: "none" }], options);
  }
}

/** Fades in the visible cards that `before` did not have. */
export function arrive(grid: HTMLElement, before: Snapshot): void {
  const cards: HTMLElement[] = [];
  for (const card of grid.children as unknown as HTMLElement[]) {
    if (before.has(card)) continue;
    // Cards come in reading order: the first one below the window ends the search.
    if (card.getBoundingClientRect().top > innerHeight) break;
    cards.push(card);
  }
  for (const card of cards) card.animate([{ opacity: 0 }, { opacity: 1 }], { duration: MOTION.medium, easing: "ease-out" });
}

/** The visible grid starts below any controls floating over the scrollport. */
export function gridViewport(scroller: HTMLElement) {
  const { left, top, bottom } = scroller.getBoundingClientRect();
  const inset = parseFloat(getComputedStyle(scroller).scrollPaddingTop) || 0;
  return { left, top: top + inset, bottom };
}

/** The card nearest the point (default: the top-left of the visible grid), for keeping it in place. */
export function anchorAt(grid: HTMLElement, scroller: HTMLElement, point?: { x: number; y: number }, snapshot?: Snapshot): HTMLElement | null {
  const view = gridViewport(scroller);
  const x = point?.x ?? view.left;
  const y = point?.y ?? view.top;
  let best: HTMLElement | null = null;
  let distance = Infinity;
  for (const card of grid.children as unknown as HTMLElement[]) {
    const r = snapshot?.get(card)?.rect ?? card.getBoundingClientRect();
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
  const before = measure(grid);
  const anchor = anchorAt(grid, scroller, point, before);
  const top = anchor ? before.get(anchor)!.rect.top : 0;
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
  let frame = 0;
  const measureOverlap = () => {
    frame = 0;
    const top = control.offsetTop - scroller.offsetTop;
    const left = control.offsetLeft - scroller.offsetLeft;
    const bottom = scroller.clientHeight - top - control.offsetHeight;
    const right = scroller.clientWidth - left - control.offsetWidth;
    const rootMargin = [top, right, bottom, left].map((n) => -Math.max(0, n) + "px").join(" ");
    observer?.disconnect();
    observer = new IntersectionObserver(([entry]) => set(!!entry?.isIntersecting), { root: scroller, rootMargin });
    observer.observe(art);
  };
  const resize = new ResizeObserver(() => {
    if (frame) cancelAnimationFrame(frame);
    frame = requestAnimationFrame(measureOverlap);
  });
  resize.observe(scroller);
  resize.observe(control);
  return () => {
    if (frame) cancelAnimationFrame(frame);
    resize.disconnect();
    observer?.disconnect();
    set(false);
  };
}
