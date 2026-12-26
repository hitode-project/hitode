import { libraryShortcutsBlocked } from "./dialog-focus";
import { tick } from "svelte";
import type { Action } from "svelte/action";
import { arrowIndex, coverSlots, moveTo } from "./arrange";
import { REFLOW, gridViewport, measure, play } from "./reflow";

/** The same cell geometry drives focus and rearrangement, even during a reflow. */
function slotsFor(grid: HTMLElement, moving?: number) {
  if (grid.hasAttribute("data-stickers")) {
    return Array.from(grid.children, el => {
      const card = el as HTMLElement;
      return { row: Number(card.dataset.row), column: card.offsetLeft, span: card.offsetWidth };
    });
  }
  const columns = getComputedStyle(grid).gridTemplateColumns.split(" ").length;
  return coverSlots([...grid.children].map((card) => card.hasAttribute("data-wide")), columns, moving);
}

export function adjacentCard(grid: HTMLElement, index: number, key: string): number {
  return arrowIndex(slotsFor(grid), index, key);
}

export interface CardDragOptions {
  /** Set when a non-scrolling wrapper clips cards to the extent of the layout. */
  scroller?: HTMLElement | undefined;
  /** Cards can be dragged to a new place (not while searching). */
  movable: boolean;
  /** A touch hold released in place opens the card's menu; null leaves holds alone. */
  onhold: ((id: string) => void) | null;
  /** The order to show while a card is dragged; null ends the preview. */
  onpreview: (ids: string[] | null) => void;
  /** A drag or Alt+arrow put `id` at a new place in `ids`, the visible order. */
  onmove: (ids: string[], id: string) => void;
  /** The card Alt+arrow moves when no card has focus (WebKit does not focus clicked buttons). */
  selected?: string | null;
}

const HOLD_MS = 350;
const MOUSE_SLOP = 4;
const TOUCH_SLOP = 8;
const EDGE = 56;
/** A slot must be this share of a card width nearer than the current one to take the card. */
const STICK = 0.2;

/**
 * Pointer and keyboard arrangement of a library grid whose children are cards
 * with `data-id`, inside its scrolling parent. A mouse drags after a few
 * pixels; a touch lifts the card after a hold, then drags it or, released in
 * place, opens its menu. While dragging, the other cards make room with FLIP
 * and the list scrolls near its edges. The grid must be `position: relative`.
 *
 * The page styles the classes it sets: `lifted` and `dragging` raise the card
 * (with the `scale` property, so it eases in), `settling` keeps it above its
 * neighbours until it lands. The pointer moves it with `translate`, which the
 * FLIP `transform` of reflow.ts composes with.
 */
export const cardDrag: Action<HTMLElement, CardDragOptions> = (grid, initial) => {
  let options = initial;
  let press: { pointer: number; card: HTMLElement; x: number; y: number; touch: boolean; timer: ReturnType<typeof setTimeout> | null; lifted: boolean } | null = null;
  let drag: {
    pointer: number; card: HTMLElement; id: string; index: number; start: string; ids: string[]; slots: { x: number; y: number }[];
    center?: { x: number; y: number };
    grab: { x: number; y: number }; stick: number; x: number; y: number; frame: number;
    view: { top: number; bottom: number }; lastScroll: number;
  } | null = null;
  let swallowClick = false;
  let swallowTimer: ReturnType<typeof setTimeout> | null = null;

  function clearClickSwallow() {
    swallowClick = false;
    if (swallowTimer !== null) {
      clearTimeout(swallowTimer);
      swallowTimer = null;
    }
    window.removeEventListener("click", windowClick, true);
  }

  function windowClick(event: MouseEvent) {
    if (!swallowClick || event.detail === 0) return;
    clearClickSwallow();
    event.preventDefault();
    event.stopImmediatePropagation();
  }

  function armClickSwallow() {
    clearClickSwallow();
    swallowClick = true;
    window.addEventListener("click", windowClick, true);
    swallowTimer = setTimeout(clearClickSwallow, 400);
  }

  const cardOf = (target: EventTarget | null) =>
    target instanceof Element ? (target.closest("[data-id]") as HTMLElement | null) : null;

  function lift(card: HTMLElement, on: boolean) {
    card.classList.toggle("lifted", on);
  }

  function endPress() {
    if (!press) return;
    if (press.timer) clearTimeout(press.timer);
    if (!drag) lift(press.card, false);
    press = null;
  }

  function down(event: PointerEvent) {
    if (drag) return;
    // A second finger is a pinch, not a hold.
    if (!event.isPrimary) return endPress();
    if (event.button !== 0) return;
    clearClickSwallow();
    const card = cardOf(event.target);
    if (!card) return;
    const touch = event.pointerType !== "mouse";
    const { onhold, movable } = options;
    if (touch ? !onhold && !movable : !movable) return;
    press = { pointer: event.pointerId, card, x: event.clientX, y: event.clientY, touch, timer: null, lifted: false };
    if (touch) {
      press.timer = setTimeout(() => {
        if (!press) return;
        press.timer = null;
        press.lifted = true;
        lift(press.card, true);
      }, HOLD_MS);
    }
  }

  function move(event: PointerEvent) {
    if (drag?.pointer === event.pointerId) {
      drag.x = event.clientX;
      drag.y = event.clientY;
      schedule();
      return;
    }
    if (press?.pointer !== event.pointerId) return;
    const distance = Math.hypot(event.clientX - press.x, event.clientY - press.y);
    if (press.touch && !press.lifted) {
      if (distance > TOUCH_SLOP) endPress();
    } else if (distance > (press.touch ? TOUCH_SLOP : MOUSE_SLOP) && options.movable) {
      begin(event);
    }
  }

  function up(event: PointerEvent) {
    // On touch devices, implicit capture starts on the hit card/child; transferring
    // capture to `grid` fires a bubbling `lostpointercapture` from that child.
    if (event.type === "lostpointercapture" && event.target !== grid) return;
    if (drag?.pointer === event.pointerId) return void finish(event.type === "pointerup");
    if (press?.pointer !== event.pointerId) return;
    const held = press.lifted && event.type === "pointerup" ? press.card.dataset.id : undefined;
    endPress();
    if (held !== undefined) {
      armClickSwallow();
      options.onhold?.(held);
    }
  }

  function begin(event: PointerEvent) {
    const { card } = press!;
    const cards = [...grid.children] as HTMLElement[];
    const box = grid.getBoundingClientRect();
    const style = getComputedStyle(grid);
    const stickers = grid.hasAttribute("data-stickers");
    const stepX = stickers ? card.offsetWidth : parseFloat(style.gridTemplateColumns) + parseFloat(style.columnGap);
    const stepY = card.offsetHeight + parseFloat(style.rowGap);
    // A wide sticker and a narrow one can share a row but have very
    // different top edges. Compare their centers in the original layout.
    const slots = stickers ? cards.map(c => ({
      x: c.offsetLeft + c.offsetWidth / 2, y: c.offsetTop + c.offsetHeight / 2,
    })) : slotsFor(grid, cards.indexOf(card)).map(({ column, row }) => ({
      x: column * stepX, y: row * stepY,
    }));
    const ids = cards.map((c) => c.dataset.id!);
    const scroller = options.scroller ?? grid.parentElement!;
    const view = gridViewport(scroller);
    drag = {
      pointer: press!.pointer, card, id: card.dataset.id!,
      ids, index: cards.indexOf(card), start: ids.join(),
      slots,
      ...(stickers ? { center: { x: card.offsetWidth / 2, y: card.offsetHeight / 2 } } : {}),
      grab: { x: press!.x - box.left - card.offsetLeft, y: press!.y - box.top - card.offsetTop },
      stick: stepX * STICK,
      x: event.clientX, y: event.clientY, frame: 0,
      view: { top: view.top, bottom: view.bottom }, lastScroll: 0,
    };
    endPress();
    clearClickSwallow();
    swallowClick = true;
    try {
      grid.setPointerCapture(drag.pointer);
    } catch {
      // Synthetic or inactive pointers cannot be captured.
    }
    for (const running of card.getAnimations({ subtree: true })) if (running.id === REFLOW) running.cancel();
    card.style.willChange = "transform";
    card.classList.add("dragging");
    grid.classList.add("arranging");
    if (stickers) options.onpreview(drag.ids);
    window.addEventListener("scroll", schedule, true);
    window.addEventListener("resize", onResize);
    schedule();
  }

  function onResize() {
    if (!drag) return;
    const scroller = options.scroller ?? grid.parentElement!;
    const view = gridViewport(scroller);
    drag.view = { top: view.top, bottom: view.bottom };
    schedule();
  }

  function schedule() {
    if (drag && !drag.frame) drag.frame = requestAnimationFrame(frame);
  }

  function stop(pending: number) {
    cancelAnimationFrame(pending);
    window.removeEventListener("scroll", schedule, true);
    window.removeEventListener("resize", onResize);
  }

  /** Once per frame: scroll near an edge, follow the pointer, find the slot under the card. */
  function frame() {
    if (!drag) return;
    drag.frame = 0;
    const scroller = options.scroller ?? grid.parentElement!;
    // Batch all DOM reads before any scrollTop or style writes.
    const box = grid.getBoundingClientRect();
    let boxTop = box.top;
    const cardOffsetX = drag.center ? drag.card.offsetLeft : 0;
    const cardOffsetY = drag.center ? drag.card.offsetTop : 0;
    const { view } = drag;
    const speed = drag.y < view.top + EDGE ? drag.y - (view.top + EDGE) : drag.y > view.bottom - EDGE ? drag.y - (view.bottom - EDGE) : 0;
    if (speed) {
      const now = performance.now();
      const dt = drag.lastScroll ? now - drag.lastScroll : 16.667;
      drag.lastScroll = now;
      const step = Math.min(dt, 50) / 16.667;
      const prevTop = scroller.scrollTop;
      const maxScroll = Math.max(0, scroller.scrollHeight - scroller.clientHeight);
      const targetTop = Math.max(0, Math.min(maxScroll, prevTop + Math.max(-1, Math.min(1, speed / EDGE)) * 16 * step));
      const actualDelta = targetTop - prevTop;
      if (actualDelta !== 0) {
        scroller.scrollTop = targetTop;
        boxTop -= actualDelta;
        schedule();
      }
    } else {
      drag.lastScroll = 0;
    }
    const x = drag.x - box.left - drag.grab.x;
    const y = drag.y - boxTop - drag.grab.y;
    // The nearest slot, with the current one favoured, so a card held on
    // the line between two slots does not make its neighbours flip back and forth.
    const cx = x + (drag.center?.x ?? 0);
    const cy = y + (drag.center?.y ?? 0);
    let index = drag.index;
    const current = drag.slots[index]!;
    // Keep the same sticky radius and tie order with one square root
    // instead of one per slot on every pointer frame.
    const radius = Math.max(0, Math.hypot(current.x - cx, current.y - cy) - drag.stick);
    let best = radius * radius;
    for (let i = 0; i < drag.slots.length && best > 0; i++) {
      const slot = drag.slots[i]!;
      const d = (slot.x - cx) ** 2 + (slot.y - cy) ** 2;
      if (d < best) { index = i; best = d; }
    }
    if (drag.ids[index] !== drag.id) {
      const before = measure(grid);
      drag.ids = moveTo(drag.ids, drag.id, index);
      drag.index = index;
      options.onpreview(drag.ids);
      const card = drag.card;
      void tick().then(() => {
        // A sticker row can rewrap on insertion. Refresh slot centers and re-anchor
        // in the same paint as its neighbours instead of matching stale coordinates.
        if (drag?.center && drag.card === card) {
          const updatedCards = [...grid.children] as HTMLElement[];
          drag.slots = updatedCards.map((c) => ({
            x: c.offsetLeft + c.offsetWidth / 2,
            y: c.offsetTop + c.offsetHeight / 2,
          }));
          card.style.translate = `${x - card.offsetLeft}px ${y - card.offsetTop}px`;
        }
        play(grid, before, { skip: card });
      });
    }
    const slot = drag.center
      ? { x: cardOffsetX, y: cardOffsetY }
      : drag.slots[drag.index]!;
    drag.card.style.translate = `${x - slot.x}px ${y - slot.y}px`;
  }

  /** Drops the card where it is shown (or puts everything back) and settles it into its slot. */
  async function finish(commit: boolean) {
    if (!drag) return;
    const { card, id, ids, start, frame: pending, pointer } = drag;
    drag = null;
    stop(pending);
    armClickSwallow();
    try {
      if (grid.hasPointerCapture(pointer)) grid.releasePointerCapture(pointer);
    } catch {
      // Pointer may already be released or disconnected.
    }
    const before = measure(grid);
    card.style.translate = "";
    card.classList.remove("dragging", "lifted");
    card.classList.add("settling");
    grid.classList.remove("arranging");
    options.onpreview(null);
    if (commit && ids.join() !== start) options.onmove(ids, id);
    await tick();
    play(grid, before);
    await Promise.allSettled(card.getAnimations().map((a) => a.finished));
    card.style.willChange = "";
    card.classList.remove("settling");
  }

  function key(event: KeyboardEvent) {
    if (!event.altKey || !options.movable || drag || !event.key.startsWith("Arrow") || libraryShortcutsBlocked()) return;
    const target = event.target as HTMLElement;
    if (target.closest("input, select, textarea, [contenteditable], [role=dialog]")) return;
    const focused = cardOf(target);
    const card = focused && grid.contains(focused)
      ? focused
      : options.selected ? (grid.querySelector(`[data-id="${CSS.escape(options.selected)}"]`) as HTMLElement | null) : null;
    if (!card) return;
    event.preventDefault();
    const ids = [...grid.children].map((c) => (c as HTMLElement).dataset.id!);
    const id = card.dataset.id!;
    const start = ids.indexOf(id);
    const index = arrowIndex(slotsFor(grid, start), start, event.key);
    if (ids[index] === id) return;
    const before = measure(grid);
    options.onmove(moveTo(ids, id, index), id);
    void tick().then(() => {
      play(grid, before);
      // Moving a node drops its focus.
      if (focused === card) card.focus({ preventScroll: true });
      card.scrollIntoView({ block: "nearest", behavior: "smooth" });
    });
  }

  function click(event: MouseEvent) {
    if (!swallowClick || event.detail === 0) return;
    clearClickSwallow();
    event.preventDefault();
    event.stopImmediatePropagation();
  }

  /** A lifted or dragged card keeps the finger; the list must not scroll under it. */
  function touchmove(event: TouchEvent) {
    if (drag || press?.lifted) event.preventDefault();
  }

  /**
   * A touch that lifted a card must not end in a click: the browser hit-tests
   * the tap again on release and would close the menu the hold just opened.
   */
  function touchend(event: TouchEvent) {
    if (swallowClick || press?.lifted || drag) event.preventDefault();
  }

  function contextmenu(event: MouseEvent) {
    if (press?.touch || drag) event.preventDefault();
  }

  function escape(event: KeyboardEvent) {
    if (event.key === "Escape" && drag) {
      event.preventDefault();
      event.stopPropagation();
      void finish(false);
    }
  }

  const listeners = [
    ["pointerdown", down], ["pointermove", move], ["pointerup", up], ["pointercancel", up],
    ["lostpointercapture", up], ["contextmenu", contextmenu],
  ] as const;
  for (const [name, handler] of listeners) grid.addEventListener(name, handler as EventListener);
  grid.addEventListener("click", click, true);
  grid.addEventListener("touchmove", touchmove, { passive: false });
  grid.addEventListener("touchend", touchend);
  window.addEventListener("keydown", escape, true);
  window.addEventListener("keydown", key);
  return {
    update(next) {
      options = next;
      if (!next.movable && drag) void finish(false);
    },
    destroy() {
      endPress();
      clearClickSwallow();
      if (drag) {
        stop(drag.frame);
        drag.card.style.translate = "";
        drag.card.style.willChange = "";
        drag.card.classList.remove("dragging", "lifted");
        grid.classList.remove("arranging");
        drag = null;
      }
      for (const [name, handler] of listeners) grid.removeEventListener(name, handler as EventListener);
      grid.removeEventListener("click", click, true);
      grid.removeEventListener("touchmove", touchmove);
      grid.removeEventListener("touchend", touchend);
      window.removeEventListener("keydown", escape, true);
      window.removeEventListener("keydown", key);
    },
  };
};
