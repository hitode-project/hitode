import { tick } from "svelte";
import { inTauri, onHostEvent } from "./bridge";
import { lastGame } from "./last-game.svelte";
import { nav } from "./nav.svelte";
import { onOverlayInput } from "./overlay";
import { selectSheet } from "./select-sheet.svelte";
import {
  findSpatialTarget,
  rangeStep,
  scrollDelta,
  type Candidate,
  type GamepadNavEvent,
  type NavDirection,
} from "./spatial-nav";

const REPEAT_DELAY_MS = 380;
const REPEAT_INTERVAL_MS = 95;
const MOUSE_EXIT_PX = 6;

const FOCUSABLE_SELECTOR = [
  'button:not(:disabled):not([aria-hidden="true"]):not(.scrim):not(.shade)',
  'a[href]:not([aria-hidden="true"])',
  'input:not(:disabled):not([type="hidden"])',
  "select:not(:disabled)",
  "textarea:not(:disabled)",
  '[tabindex]:not([tabindex="-1"]):not(:disabled)',
].join(",");

const LAYER_SELECTOR = [
  '[aria-modal="true"]',
  "[data-dialog]",
  '.textbar[role="dialog"]',
  '.page[role="dialog"]',
  '[role="menu"]',
  "aside.detail.open",
  ".add-game .options",
].join(",");

interface SavedLayerFocus {
  layer: HTMLElement;
  el: HTMLElement | null;
  key: string | null;
}

function isVisible(el: Element): el is HTMLElement {
  if (!(el instanceof HTMLElement) || !el.isConnected) return false;
  if (el.closest('[inert], [aria-hidden="true"], .occluded, .gamepad-hint-bar')) return false;
  if (el.getClientRects().length === 0) return false;
  const style = getComputedStyle(el);
  if (style.display === "none" || style.visibility === "hidden") return false;
  const rect = el.getBoundingClientRect();
  return rect.width >= 1 && rect.height >= 1;
}

function stackingPath(el: HTMLElement): number[] {
  const path: number[] = [];
  let cur: HTMLElement | null = el;
  while (cur && cur !== document.body && cur !== document.documentElement) {
    const z = getComputedStyle(cur).zIndex;
    if (z !== "auto") {
      const n = Number.parseInt(z, 10);
      if (Number.isFinite(n)) path.push(n);
    }
    cur = cur.parentElement;
  }
  path.reverse();
  return path;
}

function compareLayers(a: HTMLElement, b: HTMLElement): number {
  if (a === b) return 0;
  const pa = stackingPath(a);
  const pb = stackingPath(b);
  const len = Math.min(pa.length, pb.length);
  for (let i = 0; i < len; i++) {
    if (pa[i]! !== pb[i]!) return pa[i]! - pb[i]!;
  }
  if (a.contains(b)) return -1;
  if (b.contains(a)) return 1;
  if (pa.length !== pb.length) {
    const aNext = pa[len] ?? 0;
    const bNext = pb[len] ?? 0;
    if (aNext !== bNext) return aNext - bNext;
  }
  return a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1;
}

function findActiveLayer(): HTMLElement {
  const openDialogs = [...document.querySelectorAll<HTMLDialogElement>("dialog[open]")].filter(isVisible);
  if (openDialogs.length > 0) return openDialogs[openDialogs.length - 1]!;

  const candidates = [...document.querySelectorAll<HTMLElement>(LAYER_SELECTOR)].filter((el) => {
    if (!isVisible(el)) return false;
    if (el.hasAttribute("data-dialog")) {
      const client = el.querySelector<HTMLElement>(".client");
      if (client?.hasAttribute("inert")) return false;
    }
    if (el.getAttribute("role") === "menu") {
      const modalParent = el.parentElement?.closest<HTMLElement>('[aria-modal="true"]');
      if (modalParent && isVisible(modalParent)) return false;
    }
    return true;
  });

  if (candidates.length === 0) return document.body;
  candidates.sort(compareLayers);
  return candidates[candidates.length - 1]!;
}

function getFocusables(layer: HTMLElement): HTMLElement[] {
  return [...layer.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)].filter((el) => {
    if (!isVisible(el)) return false;
    if (el.matches(".scrim, .shade")) return false;
    return true;
  });
}

function focusKeyOf(el: HTMLElement | null): string | null {
  if (!el) return null;
  const explicit =
    el.dataset.padKey ??
    el.dataset.gpRow ??
    el.dataset.id ??
    el.dataset.control ??
    el.getAttribute("aria-label");
  if (explicit) return explicit;
  const text = el.textContent?.trim().replace(/\s+/g, " ");
  return text ? `text:${text.slice(0, 64)}` : null;
}

function findByFocusKey(focusables: readonly HTMLElement[], key: string | null): HTMLElement | null {
  if (!key) return null;
  for (const el of focusables) {
    if (focusKeyOf(el) === key) return el;
  }
  return null;
}

/**
 * Where the focus goes when the library comes back: to a control of the game
 * that led away, else to the game itself, not to the button that opened the
 * other page.
 */
function findReturn(focusables: readonly HTMLElement[], key: string | null): HTMLElement | null {
  const from = findByFocusKey(focusables, key);
  if (nav.route.name !== "library" || !lastGame.id) return from;
  if (from && !from.closest("nav, header")) return from;
  return focusables.find((el) => el.dataset.id === lastGame.id) ?? focusables.find((el) => el.hasAttribute("data-pad-default")) ?? from;
}

function pickDefaultFocus(layer: HTMLElement, focusables: readonly HTMLElement[]): HTMLElement | null {
  if (focusables.length === 0) return null;
  return (
    focusables.find((el) => el.hasAttribute("data-pad-default")) ??
    focusables.find((el) => el.getAttribute("aria-selected") === "true") ??
    (layer !== document.body
      ? focusables.find((el) => el.classList.contains("primary") && el.getAttribute("aria-disabled") !== "true")
      : undefined) ??
    focusables.find((el) => el.classList.contains("on")) ??
    focusables[0] ??
    null
  );
}

function isScrollable(el: HTMLElement): boolean {
  const style = getComputedStyle(el);
  const scrollY = (style.overflowY === "auto" || style.overflowY === "scroll") && el.scrollHeight > el.clientHeight + 2;
  const scrollX = (style.overflowX === "auto" || style.overflowX === "scroll") && el.scrollWidth > el.clientWidth + 2;
  return scrollY || scrollX;
}

function findScrollContainer(layer: HTMLElement): HTMLElement | null {
  const active = document.activeElement;
  if (active instanceof HTMLElement && layer.contains(active)) {
    let cur: HTMLElement | null = active;
    while (cur && cur !== layer.parentElement) {
      if (isScrollable(cur)) return cur;
      cur = cur.parentElement;
    }
  }
  let best: HTMLElement | null = null;
  let bestArea = 0;
  const check = (el: HTMLElement) => {
    if (!isVisible(el) || !isScrollable(el)) return;
    const rect = el.getBoundingClientRect();
    const area = rect.width * rect.height;
    if (area > bestArea) {
      bestArea = area;
      best = el;
    }
  };
  check(layer);
  for (const el of layer.querySelectorAll<HTMLElement>(".scroll, main, .middle, .items, .grid, .detail-body, .list, .intro.open p")) {
    check(el);
  }
  return best;
}

function findTabButtons(layer: HTMLElement): HTMLElement[] {
  const lists = [...layer.querySelectorAll<HTMLElement>('[data-pad-tabs], [role="tablist"]')].filter(isVisible);
  for (let i = lists.length - 1; i >= 0; i--) {
    const tabs = [...lists[i]!.querySelectorAll<HTMLElement>('[role="tab"]:not(:disabled), button:not(:disabled)')].filter(isVisible);
    if (tabs.length >= 2) return tabs;
  }
  if (layer === document.body) {
    const sideNav = document.querySelector<HTMLElement>("nav.side");
    if (sideNav && isVisible(sideNav)) {
      const items = [...sideNav.querySelectorAll<HTMLElement>("button.nav:not(:disabled)")].filter(isVisible);
      if (items.length >= 2) return items;
    }
    const chips = document.querySelector<HTMLElement>('.chips[role="group"]');
    if (chips && isVisible(chips)) {
      const items = [...chips.querySelectorAll<HTMLElement>("button.chip:not(.arrange):not(:disabled)")].filter(isVisible);
      if (items.length >= 2) return items;
    }
  }
  return [];
}

/**
 * Controller-driven spatial focus navigation across all launcher screens,
 * dialogs, and in-game overlays.
 *
 * Enters pad mode (`<html data-input="pad">`) on the first `gamepad_nav`
 * event and exits on mouse movement or pointer/touch press. Repeat and
 * right-stick scroll timers run strictly while held.
 */
class SpatialNav {
  active = $state(false);
  activeDeviceId = $state<string | null>(null);
  hasTabs = $state(false);
  hasMore = $state(false);
  inGuestDialog = $state(false);

  #installed = false;
  #heldDir: NavDirection | null = null;
  #repeatDelay: ReturnType<typeof setTimeout> | undefined;
  #repeatInterval: ReturnType<typeof setInterval> | undefined;
  #scrollX = 0;
  #scrollY = 0;
  #scrollRaf = 0;
  #lastScrollTs = 0;
  #scrollTarget: HTMLElement | null = null;
  #mouseOrigin: { x: number; y: number } | null = null;
  #lastLayer: HTMLElement | null = null;
  #layerStack: SavedLayerFocus[] = [];
  #observer: MutationObserver | null = null;
  #syncQueued = false;
  #moreHandlers: (() => boolean)[] = [];
  #tabHandlers: ((delta: -1 | 1) => boolean)[] = [];
  #overlayClaims = true;

  /** Registers a handler for Y (更多操作); returns cleanup. */
  onMore(handler: () => boolean): () => void {
    this.#moreHandlers.push(handler);
    if (this.active) this.#refreshHints();
    return () => {
      this.#moreHandlers = this.#moreHandlers.filter((h) => h !== handler);
      if (this.active) this.#refreshHints();
    };
  }

  /** Registers a handler for LB/RB (切换页面/标签); returns cleanup. */
  onTab(handler: (delta: -1 | 1) => boolean): () => void {
    this.#tabHandlers.push(handler);
    if (this.active) this.#refreshHints();
    return () => {
      this.#tabHandlers = this.#tabHandlers.filter((h) => h !== handler);
      if (this.active) this.#refreshHints();
    };
  }

  /** Captures a lightweight key for the currently focused element before a route change. */
  captureFocusKey(): string | null {
    const el = document.activeElement;
    if (!this.active && !el?.matches(":focus-visible")) return null;
    return el instanceof HTMLElement ? focusKeyOf(el) : null;
  }

  /** Restores focus after a route change finishes mounting. */
  onRouteCommitted(restoredKey: string | null): void {
    if (!this.active) {
      if (restoredKey) void tick().then(() => this.#returnKeyboardFocus(restoredKey));
      return;
    }
    this.#layerStack = [];
    this.#lastLayer = null;
    this.#scrollTarget = null;
    void tick().then(() => {
      if (!this.active) return;
      const layer = findActiveLayer();
      if (nav.route.name === "game" && layer === document.body) {
        this.exitPadMode();
        return;
      }
      this.#lastLayer = layer;
      const focusables = getFocusables(layer);
      const target = findReturn(focusables, restoredKey) ?? pickDefaultFocus(layer, focusables);
      this.#focus(target, false);
      this.#refreshHints(layer);
    });
  }

  /** Back by keyboard lands on the control that led away, or on the last game, unless the page chose one. */
  #returnKeyboardFocus(key: string): void {
    const active = document.activeElement;
    // The sidebar stays through the change and keeps the button that led away.
    const stayed = nav.route.name === "library" && !!lastGame.id && !!active?.closest("nav");
    if (active && active !== document.body && !stayed) return;
    findReturn(getFocusables(findActiveLayer()), key)?.focus({ preventScroll: true });
  }

  /** Installs global host and pointer listeners; call once from App.svelte. */
  install(): () => void {
    if (this.#installed || typeof window === "undefined") return () => {};
    this.#installed = true;

    const stopHost = inTauri ? onHostEvent<GamepadNavEvent>("gamepad_nav", (ev) => this.handleEvent(ev)) : () => {};
    const stopOverlay = onOverlayInput((input) => {
      const claims = input.modal || input.wantsKeyboard;
      this.#overlayClaims = claims;
      if (nav.route.name === "game" && !claims && this.active) {
        this.exitPadMode();
      }
    });
    const onCustom = (event: Event) => {
      const detail = (event as CustomEvent<GamepadNavEvent>).detail;
      if (detail) this.handleEvent(detail);
    };
    const onPointerDown = (event: PointerEvent) => {
      if (event.isTrusted) this.exitPadMode();
    };
    const onPointerMove = (event: PointerEvent) => {
      if (!this.active || !event.isTrusted || event.pointerType !== "mouse") return;
      if (!this.#mouseOrigin) {
        this.#mouseOrigin = { x: event.clientX, y: event.clientY };
        return;
      }
      if (Math.hypot(event.clientX - this.#mouseOrigin.x, event.clientY - this.#mouseOrigin.y) >= MOUSE_EXIT_PX) {
        this.exitPadMode();
      }
    };
    const onTouchStart = () => this.exitPadMode();
    const onBlur = () => {
      this.#stopRepeat();
      this.#stopScroll();
    };
    const onFocusIn = () => {
      if (this.active) this.#refreshHints();
    };

    window.addEventListener("hitode:gamepad-nav", onCustom);
    window.addEventListener("pointerdown", onPointerDown, true);
    window.addEventListener("pointermove", onPointerMove, { capture: true, passive: true });
    window.addEventListener("touchstart", onTouchStart, { capture: true, passive: true });
    window.addEventListener("blur", onBlur);
    document.addEventListener("focusin", onFocusIn, true);
    nav.setFocusHooks({
      capture: () => this.captureFocusKey(),
      restore: (key) => this.onRouteCommitted(key),
    });

    return () => {
      this.#installed = false;
      stopHost();
      stopOverlay();
      nav.setFocusHooks(null);
      window.removeEventListener("hitode:gamepad-nav", onCustom);
      window.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("pointermove", onPointerMove, true);
      window.removeEventListener("touchstart", onTouchStart, true);
      window.removeEventListener("blur", onBlur);
      document.removeEventListener("focusin", onFocusIn, true);
      this.exitPadMode();
    };
  }

  enterPadMode(deviceId?: string): void {
    if (deviceId) this.activeDeviceId = deviceId;
    if (!this.active) {
      this.active = true;
      this.#mouseOrigin = null;
      document.documentElement.dataset.input = "pad";
      this.#startObserver();
      queueMicrotask(() => {
        if (this.active) this.#syncLayerFocus();
      });
    }
  }

  exitPadMode(): void {
    this.#stopRepeat();
    this.#stopScroll();
    this.#stopObserver();
    this.#mouseOrigin = null;
    this.#layerStack = [];
    this.#lastLayer = null;
    if (!this.active) return;
    this.active = false;
    delete document.documentElement.dataset.input;
    const active = document.activeElement;
    if (active instanceof HTMLElement && active.tagName !== "INPUT" && active.tagName !== "TEXTAREA") {
      active.blur();
    }
  }

  handleEvent(event: GamepadNavEvent): void {
    if (event.kind === "scroll") {
      this.#handleScroll(event.deviceId, event.x, event.y);
      return;
    }
    const { deviceId, action, down } = event;
    if (action === "up" || action === "down" || action === "left" || action === "right") {
      if (down) {
        this.enterPadMode(deviceId);
        this.#startRepeat(action);
      } else if (this.#heldDir === action) {
        this.#stopRepeat();
      }
      return;
    }
    if (!down) return;
    this.enterPadMode(deviceId);
    if (action === "confirm") this.#confirm();
    else if (action === "cancel") this.#cancel();
    else if (action === "more") this.#more();
    else if (action === "prev") this.#switchTab(-1);
    else if (action === "next") this.#switchTab(1);
  }

  #startObserver(): void {
    if (this.#observer || typeof MutationObserver === "undefined") return;
    this.#observer = new MutationObserver(() => {
      if (!this.active || this.#syncQueued) return;
      this.#syncQueued = true;
      queueMicrotask(() => {
        this.#syncQueued = false;
        if (this.active) this.#syncLayerFocus();
      });
    });
    this.#observer.observe(document.body, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["open", "class", "inert", "aria-modal"],
    });
  }

  #stopObserver(): void {
    this.#observer?.disconnect();
    this.#observer = null;
    this.#syncQueued = false;
  }

  #syncLayerFocus(): void {
    const layer = findActiveLayer();
    if (layer !== this.#lastLayer) this.#scrollTarget = null;
    if (nav.route.name === "game" && layer === document.body && !this.#overlayClaims) {
      this.exitPadMode();
      return;
    }
    const prev = this.#lastLayer;
    const active = document.activeElement instanceof HTMLElement ? document.activeElement : null;

    if (prev && prev !== layer) {
      const prevStillOpen =
        prev.isConnected && isVisible(prev) && (!(prev instanceof HTMLDialogElement) || prev.open);
      const returningToStacked = this.#layerStack.some((entry) => entry.layer === layer);
      if (layer !== document.body && prevStillOpen && !returningToStacked) {
        // Opening a new layer over the previous one: remember where focus was.
        const savedEl = active && prev.contains(active) ? active : null;
        this.#layerStack.push({ layer: prev, el: savedEl, key: focusKeyOf(savedEl) });
        if (this.#layerStack.length > 12) this.#layerStack.shift();
      } else {
        // Closing back to an earlier layer: restore its focus if saved.
        while (this.#layerStack.length > 0) {
          const top = this.#layerStack.pop()!;
          if (top.layer === layer || !top.layer.isConnected) {
            const focusables = getFocusables(layer);
            const restored =
              (top.el && top.el.isConnected && focusables.includes(top.el) ? top.el : null) ??
              findByFocusKey(focusables, top.key) ??
              pickDefaultFocus(layer, focusables);
            this.#lastLayer = layer;
            this.#focus(restored, false);
            this.#refreshHints(layer);
            return;
          }
        }
      }
    }

    this.#lastLayer = layer;
    const focusables = getFocusables(layer);
    if (!active || !layer.contains(active) || !focusables.includes(active)) {
      this.#focus(pickDefaultFocus(layer, focusables), false);
    }
    this.#refreshHints(layer);
  }

  #refreshHints(layer = findActiveLayer()): void {
    this.inGuestDialog = layer.hasAttribute("data-dialog");
    this.hasTabs = this.#tabHandlers.length > 0 || findTabButtons(layer).length >= 2;
    this.hasMore =
      this.#moreHandlers.length > 0 ||
      [...layer.querySelectorAll<HTMLElement>("[data-pad-more]")].some(isVisible);
  }

  #focus(el: HTMLElement | null, smooth = true): void {
    if (!el) return;
    el.focus({ preventScroll: true });
    el.scrollIntoView({
      block: "nearest",
      inline: "nearest",
      behavior: smooth && !matchMedia("(prefers-reduced-motion: reduce)").matches ? "smooth" : "instant",
    });
  }

  #startRepeat(dir: NavDirection): void {
    this.#stopRepeat();
    this.#heldDir = dir;
    this.#stepDirection(dir);
    this.#repeatDelay = setTimeout(() => {
      this.#repeatDelay = undefined;
      this.#repeatInterval = setInterval(() => {
        if (this.#heldDir === dir) this.#stepDirection(dir);
      }, REPEAT_INTERVAL_MS);
    }, REPEAT_DELAY_MS);
  }

  #stopRepeat(): void {
    this.#heldDir = null;
    if (this.#repeatDelay !== undefined) {
      clearTimeout(this.#repeatDelay);
      this.#repeatDelay = undefined;
    }
    if (this.#repeatInterval !== undefined) {
      clearInterval(this.#repeatInterval);
      this.#repeatInterval = undefined;
    }
  }

  #stepDirection(dir: NavDirection): void {
    const layer = findActiveLayer();
    this.#lastLayer = layer;
    const focusables = getFocusables(layer);
    this.#refreshHints(layer);
    if (focusables.length === 0) return;

    const current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    if (!current || !layer.contains(current) || !focusables.includes(current)) {
      this.#focus(pickDefaultFocus(layer, focusables), false);
      return;
    }

    if (current instanceof HTMLInputElement && current.type === "range" && (dir === "left" || dir === "right")) {
      const next = rangeStep(
        Number(current.min || 0),
        Number(current.max || 100),
        Number(current.step || 1),
        Number(current.value || 0),
        dir === "right" ? 1 : -1,
      );
      if (String(next) !== current.value) {
        current.value = String(next);
        current.dispatchEvent(new Event("input", { bubbles: true }));
        current.dispatchEvent(new Event("change", { bubbles: true }));
      }
      return;
    }

    const from = current.getBoundingClientRect();
    const candidates: Candidate<HTMLElement>[] = [];
    for (const el of focusables) {
      if (el === current) continue;
      candidates.push({ item: el, rect: el.getBoundingClientRect() });
    }
    const target = findSpatialTarget(from, candidates, dir);
    if (target) this.#focus(target, true);
  }

  #confirm(): void {
    const layer = findActiveLayer();
    this.#lastLayer = layer;
    const focusables = getFocusables(layer);
    this.#refreshHints(layer);
    const current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    if (!current || !layer.contains(current) || !focusables.includes(current)) {
      this.#focus(pickDefaultFocus(layer, focusables), false);
      return;
    }
    if (current.getAttribute("aria-disabled") === "true") return;
    if (current instanceof HTMLSelectElement) {
      selectSheet.show(current, true);
      return;
    }
    if (current instanceof HTMLInputElement && current.type === "range") {
      return;
    }
    // Remember current focus before clicking in case the click opens a subview/modal.
    const savedKey = focusKeyOf(current);
    const prevLayer = layer;
    current.click();
    queueMicrotask(() => {
      if (!this.active) return;
      const next = findActiveLayer();
      const prevStillOpen =
        prevLayer.isConnected &&
        isVisible(prevLayer) &&
        (!(prevLayer instanceof HTMLDialogElement) || prevLayer.open);
      const returningToStacked = this.#layerStack.some((entry) => entry.layer === next);
      if (next !== prevLayer && next !== document.body && prevStillOpen && !returningToStacked) {
        this.#layerStack.push({ layer: prevLayer, el: current, key: savedKey });
        if (this.#layerStack.length > 12) this.#layerStack.shift();
        this.#lastLayer = next;
        this.#focus(pickDefaultFocus(next, getFocusables(next)), false);
      } else if (next !== prevLayer) {
        this.#syncLayerFocus();
        return;
      } else if (!current.isConnected) {
        // In-place view swap inside the same container (e.g. Game.svelte pause subviews).
        this.#layerStack.push({ layer: prevLayer, el: null, key: savedKey });
        if (this.#layerStack.length > 12) this.#layerStack.shift();
        this.#focus(pickDefaultFocus(next, getFocusables(next)), false);
      }
      this.#refreshHints(next);
    });
  }

  #cancel(): void {
    const layer = findActiveLayer();
    if (layer.hasAttribute("data-dialog")) {
      layer.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
      return;
    }
    const handled = nav.requestBack();
    if (!handled && layer instanceof HTMLDialogElement && layer.open) {
      layer.close();
    }
    queueMicrotask(() => {
      if (this.active) this.#syncLayerFocus();
    });
  }

  #more(): void {
    for (let i = this.#moreHandlers.length - 1; i >= 0; i--) {
      if (this.#moreHandlers[i]?.()) return;
    }
    const layer = findActiveLayer();
    const btn = [...layer.querySelectorAll<HTMLElement>("[data-pad-more]")].find(isVisible);
    if (btn) btn.click();
  }

  #switchTab(delta: -1 | 1): void {
    for (let i = this.#tabHandlers.length - 1; i >= 0; i--) {
      if (this.#tabHandlers[i]?.(delta)) return;
    }
    const layer = findActiveLayer();
    const tabs = findTabButtons(layer);
    if (tabs.length < 2) return;
    let idx = tabs.findIndex(
      (el) =>
        el.getAttribute("aria-selected") === "true" ||
        el.getAttribute("aria-current") === "page" ||
        el.getAttribute("aria-pressed") === "true" ||
        el.classList.contains("on"),
    );
    if (idx < 0) idx = 0;
    const next = tabs[(idx + delta + tabs.length) % tabs.length]!;
    const wasInTabs =
      document.activeElement instanceof HTMLElement &&
      tabs.some((tab) => tab === document.activeElement);
    next.click();
    if (wasInTabs) this.#focus(next, true);
  }

  #handleScroll(deviceId: string, x: number, y: number): void {
    this.#scrollX = x;
    this.#scrollY = y;
    if (x === 0 && y === 0) {
      this.#stopScroll();
      return;
    }
    this.enterPadMode(deviceId);
    if (!this.#scrollRaf) {
      this.#lastScrollTs = performance.now();
      this.#scrollRaf = requestAnimationFrame(this.#tickScroll);
    }
  }

  #tickScroll = (now: number): void => {
    this.#scrollRaf = 0;
    if (!this.active || (this.#scrollX === 0 && this.#scrollY === 0)) return;
    const dt = Math.max(0, (now - this.#lastScrollTs) / 1000);
    this.#lastScrollTs = now;
    const { dx, dy } = scrollDelta(this.#scrollX, this.#scrollY, dt);
    if (!this.#scrollTarget || !this.#scrollTarget.isConnected) {
      this.#scrollTarget = findScrollContainer(findActiveLayer());
    }
    const scroller = this.#scrollTarget;
    if (scroller) {
      if (Math.abs(dy) > 0.1) scroller.scrollTop += dy;
      if (Math.abs(dx) > 0.1) scroller.scrollLeft += dx;
    }
    this.#scrollRaf = requestAnimationFrame(this.#tickScroll);
  };

  #stopScroll(): void {
    this.#scrollX = 0;
    this.#scrollY = 0;
    this.#scrollTarget = null;
    if (this.#scrollRaf) {
      cancelAnimationFrame(this.#scrollRaf);
      this.#scrollRaf = 0;
    }
  }
}

export const spatialNav = new SpatialNav();
