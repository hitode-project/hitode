import type { Action } from "svelte/action";

type Point = { x: number; y: number };

// An outgoing row can be back under the fingers on the very next frame.
// Keep its bitmap until the final layout, then ask the observer again.
const held = new WeakMap<HTMLElement, Set<() => void>>();

export function holdCovers(scroller: HTMLElement) {
  const pending = new Set<() => void>();
  held.set(scroller, pending);
  return () => {
    held.delete(scroller);
    for (const check of pending) check();
    pending.clear();
  };
}

export function deferCoverExit(scroller: HTMLElement, check: () => void) {
  return held.get(scroller)?.add(check);
}

export interface Pinch {
  /** Off: pinches pass through untouched. */
  enabled: boolean;
  /** A freely scaled surface responds sooner than the stepped column grid. */
  continuous?: boolean;
  /** The gesture so far: `scale` against its start, which was at `at` on screen. */
  onpinch: (scale: number, at: Point) => void;
  /** The fingers lifted. */
  onend: () => void;
}

/** Ctrl/⌘ + wheel has no end event; a pause this long ends it. */
const WHEEL_END_MS = 160;
/** Two fingers on a screen pinch only once their distance changed this much (px)… */
const TOUCH_SLOP = 24;
const CONTINUOUS_SLOP = 4;
/** …and then scale the covers by this power of their spread, a little less than one to one. */
const TOUCH_GAIN = 0.75;

/**
 * Continuous pinches over the library grid: WebKit's trackpad gesture
 * events (macOS, iOS), two-finger touches (Android, iOS), and Ctrl/⌘ + wheel,
 * which Chromium sends for a trackpad pinch and a mouse sends with the key
 * held. One source owns a gesture until it ends.
 *
 * A second finger is often an accident: two fingers on a screen pinch only
 * after their distance changes beyond the threshold, and not when they
 * land on a list that is already scrolling.
 */
export const gridZoom: Action<HTMLElement, Pinch> = (node, initial) => {
  let pinch = initial;
  let gesture: {
    source: "wheel" | "webkit" | "touch";
    at: Point;
    scale: number;
    span: number;
    armed: boolean;
    scroll: boolean;
    ids?: [number, number];
  } | null = null;
  let wheelTimer: ReturnType<typeof setTimeout> | undefined;

  function start(source: "wheel" | "webkit" | "touch", at: Point, span = 0, ids?: [number, number]): boolean {
    if (!pinch.enabled || (gesture && gesture.source !== source)) return false;
    gesture ??= { source, at, scale: 1, span, armed: source !== "touch", scroll: false, ...(ids ? { ids } : {}) };
    return true;
  }

  function update(scale: number) {
    if (!gesture) return;
    gesture.scale = scale;
    pinch.onpinch(scale, gesture.at);
  }

  function end() {
    clearTimeout(wheelTimer);
    wheelTimer = undefined;
    if (!gesture) return;
    const { armed } = gesture;
    gesture = null;
    if (armed) pinch.onend();
  }

  function onwheel(event: WheelEvent) {
    if ((!event.ctrlKey && !event.metaKey) || !start("wheel", { x: event.clientX, y: event.clientY })) return;
    event.preventDefault();
    // A single mouse notch can report 100 pixels. Keep small trackpad
    // deltas intact without jumping straight to either zoom limit.
    const limit = pinch.continuous ? 14 : 50;
    update(gesture!.scale * Math.exp(-Math.max(-limit, Math.min(limit, event.deltaY)) / 100));
    clearTimeout(wheelTimer);
    wheelTimer = setTimeout(end, WHEEL_END_MS);
  }

  // WebKit GestureEvent: `scale` is already relative to the gesture start.
  type GestureEvent = UIEvent & { scale: number; clientX: number; clientY: number };
  function ongesturestart(event: Event) {
    const e = event as GestureEvent;
    if (start("webkit", { x: e.clientX, y: e.clientY })) event.preventDefault();
  }
  function ongesturechange(event: Event) {
    if (gesture?.source !== "webkit") return;
    event.preventDefault();
    update((event as GestureEvent).scale);
  }
  function ongestureend(event: Event) {
    if (gesture?.source !== "webkit") return;
    event.preventDefault();
    end();
  }

  const span = (a: Touch, b: Touch) =>
    Math.hypot(a.clientX - b.clientX, a.clientY - b.clientY);
  const middle = (a: Touch, b: Touch) =>
    ({ x: (a.clientX + b.clientX) / 2, y: (a.clientY + b.clientY) / 2 });
  const pair = (touches: TouchList, ids?: [number, number]): [Touch, Touch] | null => {
    if (touches.length < 2) return null;
    if (!ids) return touches.length === 2 ? [touches[0]!, touches[1]!] : null;
    let first: Touch | undefined;
    let second: Touch | undefined;
    for (let i = 0; i < touches.length; i++) {
      const t = touches[i]!;
      if (first === undefined && t.identifier === ids[0]) first = t;
      else if (second === undefined && t.identifier === ids[1]) second = t;
    }
    return first && second ? [first, second] : null;
  };

  function ontouchstart(event: TouchEvent) {
    if (event.touches.length !== 2) return;
    const a = event.touches[0]!;
    const b = event.touches[1]!;
    const ids: [number, number] | undefined =
      typeof a.identifier === "number" && typeof b.identifier === "number"
        ? [a.identifier, b.identifier]
        : undefined;
    start("touch", middle(a, b), Math.max(1, span(a, b)), ids);
  }
  function ontouchmove(event: TouchEvent) {
    if (gesture?.source !== "touch" || gesture.scroll) return;
    const active = pair(event.touches, gesture.ids);
    if (!active) return;
    // The list already scrolls, and the browser keeps these fingers for it.
    if (!event.cancelable) return void (gesture.scroll = true);
    // Held from the first move: Chromium keeps a gesture it saw move unhindered.
    event.preventDefault();
    const [a, b] = active;
    const now = span(a, b);
    if (!gesture.armed) {
      if (Math.abs(now - gesture.span) < (pinch.continuous ? CONTINUOUS_SLOP : TOUCH_SLOP)) return;
      gesture.armed = true;
      gesture.at = middle(a, b);
      if (!pinch.continuous) gesture.span = Math.max(1, now);
    }
    update((now / gesture.span) ** TOUCH_GAIN);
  }
  function ontouchend(event: TouchEvent) {
    if (gesture?.source !== "touch") return;
    if (event.touches.length < 2 || (gesture.ids && !pair(event.touches, gesture.ids))) end();
  }

  const listeners = [
    ["wheel", onwheel, { passive: false }],
    ["gesturestart", ongesturestart, { passive: false }],
    ["gesturechange", ongesturechange, { passive: false }],
    ["gestureend", ongestureend, { passive: false }],
    ["touchstart", ontouchstart, { passive: true }],
    ["touchmove", ontouchmove, { passive: false }],
    ["touchend", ontouchend, { passive: true }],
    ["touchcancel", ontouchend, { passive: true }],
  ] as const;
  for (const [name, handler, options] of listeners) node.addEventListener(name, handler as EventListener, options);
  return {
    update(next) {
      pinch = next;
      if (!next.enabled && gesture) end();
    },
    destroy() {
      end();
      for (const [name, handler] of listeners) node.removeEventListener(name, handler as EventListener);
    },
  };
};
