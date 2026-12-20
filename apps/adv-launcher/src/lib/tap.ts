/** Delay before a stationary press in an Android gesture strip promotes to a hold. */
export const EDGE_HOLD_MS = 120;
/** Synthetic press duration for a quick uncancelled tap in an edge strip. */
export const EDGE_TAP_PULSE_MS = 100;
const SLOP = 10;
let nextPulseId = -1;

/**
 * Suppresses native browser/WebView long-press gesture recognition (such as
 * Android Chromium's ~400 ms GestureLongPress haptic + pointercancel) on
 * holdable touch controls while preserving Pointer Events and OS edge cancels.
 */
export function suppressLongPress(node: Element): () => void {
  const prevent = (event: Event) => {
    event.preventDefault();
  };
  node.addEventListener("touchstart", prevent, { passive: false });
  return () => {
    node.removeEventListener("touchstart", prevent);
  };
}

/** A touch that turned into a drag or was cancelled cannot activate a button. */
export function tap(run: () => void) {
  let start: { id: number; x: number; y: number } | null = null;
  let cancelled = false;

  function track(event: PointerEvent) {
    if (start?.id === event.pointerId &&
        Math.hypot(event.clientX - start.x, event.clientY - start.y) > SLOP) {
      cancelled = true;
    }
  }

  return {
    onpointerdown(event: PointerEvent) {
      if (!event.isPrimary) return;
      start = event.pointerType === "touch" ? { id: event.pointerId, x: event.clientX, y: event.clientY } : null;
      cancelled = false;
    },
    onpointermove: track,
    onpointerup: track,
    onpointercancel(event: PointerEvent) {
      if (start?.id !== event.pointerId) return;
      cancelled = true;
      start = null;
    },
    onclick(event: MouseEvent) {
      if (!cancelled || event.detail === 0) run();
    },
  };
}

export interface ControlOptions {
  /** Whether a touch press started inside an Android system gesture strip. */
  isEdge: (event: PointerEvent) => boolean;
  /** When true, activates only on a completed uncancelled tap (no sustained hold). */
  isTapOnly?: () => boolean;
  /** Called when a tap-only control activates. */
  onTap?: () => void;
  /** Called when a holdable control engages (`true`) or releases (`false`). */
  onChange: (down: boolean, pointerId: number) => void;
  /** Optional guard; returning true suppresses new presses (e.g. layout edit mode). */
  disabled?: () => boolean;
  edgeHoldMs?: number;
  tapPulseMs?: number;
}

/**
 * Svelte attachment for in-game overlay keys and mouse buttons.
 * Attaches DOM listeners directly once on mount so Svelte reactive attribute
 * updates never recreate closure state mid-hold, suppresses native WebView
 * long-press recognition via non-passive `touchstart`, and releases any held
 * key or pending timer automatically on unmount.
 *
 * Outside an Android gesture strip a holdable press engages immediately and
 * stays held until lift; inside an Android gesture strip a swipe is ignored
 * so system navigation stays intact (AND-APP-18), a quick tap pulses on lift,
 * and a stationary press promotes to a full hold after `EDGE_HOLD_MS`.
 */
export function attachControl(options: ControlOptions): (node: Element) => () => void {
  const edgeHoldMs = options.edgeHoldMs ?? EDGE_HOLD_MS;
  const tapPulseMs = options.tapPulseMs ?? EDGE_TAP_PULSE_MS;

  return (node: Element) => {
    const el = node as HTMLElement;
    const pulseId = nextPulseId--;
    let active: { id: number } | null = null;
    let pending: {
      id: number;
      x: number;
      y: number;
      moved: boolean;
      tapOnly: boolean;
      timer: ReturnType<typeof setTimeout> | undefined;
    } | null = null;
    let pulseTimer: ReturnType<typeof setTimeout> | undefined;
    let pulsing = false;

    function setPressed(pressed: boolean) {
      if (!el.dataset) return;
      if (pressed) el.dataset.pressed = "true";
      else delete el.dataset.pressed;
    }

    function capture(id: number) {
      try {
        el.setPointerCapture?.(id);
      } catch {
        // Synthetic events in tests or detached nodes may reject pointer capture.
      }
    }

    function clearPending() {
      if (pending?.timer !== undefined) clearTimeout(pending.timer);
      pending = null;
    }

    function clearPulse(release: boolean) {
      if (pulseTimer !== undefined) {
        clearTimeout(pulseTimer);
        pulseTimer = undefined;
      }
      if (pulsing) {
        pulsing = false;
        if (!active) setPressed(false);
        if (release) options.onChange(false, pulseId);
      }
    }

    function engage(id: number) {
      clearPulse(true);
      capture(id);
      active = { id };
      setPressed(true);
      options.onChange(true, id);
    }

    function releaseActive() {
      if (!active) return;
      const { id } = active;
      active = null;
      if (!pulsing) setPressed(false);
      options.onChange(false, id);
    }

    function triggerTapPulse() {
      clearPulse(true);
      pulsing = true;
      setPressed(true);
      options.onChange(true, pulseId);
      pulseTimer = setTimeout(() => {
        pulseTimer = undefined;
        if (pulsing) {
          pulsing = false;
          if (!active) setPressed(false);
          options.onChange(false, pulseId);
        }
      }, tapPulseMs);
    }

    function onTouchStart(event: Event) {
      if (!options.disabled?.()) event.preventDefault();
    }

    function onPointerDown(raw: Event) {
      const event = raw as PointerEvent;
      if (options.disabled?.()) return;
      event.preventDefault();
      if (options.isTapOnly?.()) {
        if (pending || active) return;
        capture(event.pointerId);
        const edge = options.isEdge(event);
        pending = {
          id: event.pointerId,
          x: event.clientX,
          y: event.clientY,
          moved: false,
          tapOnly: true,
          timer: undefined,
        };
        if (!edge) setPressed(true);
        return;
      }
      if (options.isEdge(event)) {
        if (active || pending) return;
        // Capture immediately so a pointer that drifts off the button's border
        // before EDGE_HOLD_MS still delivers pointerup/pointercancel/lostpointercapture
        // and can never promote a lifted finger into a stuck hold.
        capture(event.pointerId);
        const entry = {
          id: event.pointerId,
          x: event.clientX,
          y: event.clientY,
          moved: false,
          tapOnly: false,
          timer: undefined as ReturnType<typeof setTimeout> | undefined,
        };
        entry.timer = setTimeout(() => {
          entry.timer = undefined;
          const stillCaptured = el.hasPointerCapture ? el.hasPointerCapture(entry.id) : true;
          if (
            pending !== entry ||
            entry.moved ||
            options.disabled?.() ||
            el.isConnected === false ||
            !stillCaptured
          ) {
            if (pending === entry) pending = null;
            return;
          }
          pending = null;
          engage(entry.id);
        }, edgeHoldMs);
        pending = entry;
        return;
      }
      if (active) return;
      clearPending();
      engage(event.pointerId);
    }

    function onPointerMove(raw: Event) {
      const event = raw as PointerEvent;
      if (options.disabled?.()) return;
      if (pending && pending.id === event.pointerId && !pending.moved) {
        if (Math.hypot(event.clientX - pending.x, event.clientY - pending.y) > SLOP) {
          pending.moved = true;
          if (pending.tapOnly) setPressed(false);
          if (pending.timer !== undefined) {
            clearTimeout(pending.timer);
            pending.timer = undefined;
          }
        }
      }
    }

    function onPointerUp(raw: Event) {
      const event = raw as PointerEvent;
      if (pending && pending.id === event.pointerId) {
        const p = pending;
        clearPending();
        if (p.tapOnly) setPressed(false);
        if (
          !options.disabled?.() &&
          !p.moved &&
          Math.hypot(event.clientX - p.x, event.clientY - p.y) <= SLOP
        ) {
          if (p.tapOnly) options.onTap?.();
          else triggerTapPulse();
        }
        return;
      }
      if (active && active.id === event.pointerId) {
        releaseActive();
      }
    }

    function onPointerCancel(raw: Event) {
      const event = raw as PointerEvent;
      if (event.type === "lostpointercapture" && event.target && event.target !== node) return;
      if (pending && pending.id === event.pointerId) {
        const wasTapOnly = pending.tapOnly;
        clearPending();
        if (wasTapOnly) setPressed(false);
        return;
      }
      if (active && active.id === event.pointerId) {
        releaseActive();
      }
    }

    function onClick(raw: Event) {
      const event = raw as MouseEvent;
      if (options.disabled?.() || event.detail !== 0) return;
      if (options.isTapOnly?.()) options.onTap?.();
      else triggerTapPulse();
    }

    function onContextMenu(event: Event) {
      event.preventDefault();
    }

    node.addEventListener("touchstart", onTouchStart, { passive: false });
    node.addEventListener("pointerdown", onPointerDown);
    node.addEventListener("pointermove", onPointerMove);
    node.addEventListener("pointerup", onPointerUp);
    node.addEventListener("pointercancel", onPointerCancel);
    node.addEventListener("lostpointercapture", onPointerCancel);
    node.addEventListener("click", onClick);
    node.addEventListener("contextmenu", onContextMenu);

    return () => {
      node.removeEventListener("touchstart", onTouchStart);
      node.removeEventListener("pointerdown", onPointerDown);
      node.removeEventListener("pointermove", onPointerMove);
      node.removeEventListener("pointerup", onPointerUp);
      node.removeEventListener("pointercancel", onPointerCancel);
      node.removeEventListener("lostpointercapture", onPointerCancel);
      node.removeEventListener("click", onClick);
      node.removeEventListener("contextmenu", onContextMenu);
      clearPending();
      clearPulse(true);
      releaseActive();
      setPressed(false);
    };
  };
}
