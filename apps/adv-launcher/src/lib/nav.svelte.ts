import { flushSync, tick } from "svelte";
import { inTauri } from "./bridge";
import { coverInFlight, findCover, landLater, markCover, pressThrough, resumeFlight } from "./cover-flight";
import { claimMotion, device } from "./device.svelte";
import { reducedMotion } from "./reflow";
import type { LibraryFilter } from "./types";
import type { Source } from "./metadata";
import type { LaunchProblem } from "./launch-problem";
import type { CrashEntry } from "./failures.svelte";

/** Which screen edge triggered a mobile swipe-back gesture, when known. */
export type BackEdge = "left" | "right";

/** Every screen of the launcher; the game screen hosts the in-game overlay. */
export type Route =
  | { name: "library"; filter: LibraryFilter }
  | { name: "stats" }
  | { name: "import" }
  | { name: "scan" }
  | { name: "network" }
  | { name: "install"; gameId?: string }
  | { name: "settings" }
  | { name: "play-accounts" }
  | { name: "game-review"; gameId: string }
  | { name: "about" }
  | { name: "advanced" }
  | { name: "diagnostics" }
  | { name: "reports" }
  | { name: "appearance" }
  | { name: "cards" }
  | { name: "covers" }
  | { name: "gamepad" }
  | { name: "radial" }
  | { name: "subtitles" }
  | { name: "game-storage" }
  | { name: "screenshot-storage" }
  | { name: "save-storage" }
  | { name: "save-sync" }
  | { name: "wine-env" }
  | { name: "game-files"; gameId: string }
  | { name: "game-saves"; gameId: string }
  | { name: "game-run"; gameId: string }
  | { name: "game-settings"; gameId: string }
  | { name: "game-advanced"; gameId: string }
  | { name: "recovery"; gameId: string; problem: LaunchProblem }
  | { name: "report"; gameId: string; crash?: CrashEntry; problem?: LaunchProblem }
  | { name: "launch"; gameId: string; skipSync?: boolean; exe?: string }
  | { name: "game"; gameId: string };

const HOME: Route = { name: "library", filter: "all" };
const FILTERS = ["all", "recent", "favorite", "unstarted"];
const PLAIN = ["play-accounts", "stats", "import", "scan", "network", "settings", "about", "advanced", "diagnostics", "reports", "appearance", "cards", "covers", "gamepad", "radial", "subtitles", "game-storage", "screenshot-storage", "save-storage", "save-sync", "wine-env"];
const PER_GAME = ["game-review", "game-settings", "game-advanced", "game-saves", "game-run", "game-files", "report", "launch", "game", "install"];

/** The screen a location hash names: `#/settings`, `#/library/recent`, `#/launch/g1`. */
export function parseHash(hash: string): Route {
  let name: string;
  let arg: string;
  try {
    [name = "", arg = ""] = hash.replace(/^#\/?/, "").split("/").map(decodeURIComponent);
  } catch {
    return HOME;
  }
  if (name === "library" && FILTERS.includes(arg)) return { name, filter: arg as LibraryFilter };
  if (PLAIN.includes(name)) return { name } as Route;
  if (PER_GAME.includes(name) && arg) return { name, gameId: arg } as Route;
  return HOME;
}

export function routeHash(route: Route): string {
  // A snapshot stays in memory. Reloading must not silently switch to a live report.
  if (route.name === "report" && (route.crash || route.problem?.archive)) return "#/reports";
  if (route.name === "recovery" || (route.name === "report" && route.problem)) return "";
  if (route.name === "library") return route.filter === "all" ? "" : `#/library/${route.filter}`;
  return "gameId" in route ? `#/${route.name}/${encodeURIComponent(route.gameId)}` : `#/${route.name}`;
}

/** How a screen change moves: a push, a pop, a crossfade between peers, or a crossfade under a flying cover. */
type Motion = "forward" | "back" | "fade" | "cover";

/** The game whose cover connects two screens: into the launch screen, and from there back to the library. */
function sharedCover(from: Route, to: Route): string | null {
  if (to.name === "launch" && from.name !== "launch") return to.gameId;
  return from.name === "launch" && to.name === "library" ? from.gameId : null;
}

/** View state belongs to one visit, never to a URL or a future visit. */
type Visit = {
  onboarding?: boolean;
  importLibrary?: boolean;
  matchUnlinked?: boolean;
  cloudOffer?: string;
  libraryQuery?: string; reviewSource?: Source; focusSync?: boolean; browseCloud?: boolean; focusCompanion?: boolean; shareGame?: string | undefined; receivePeer?: string };

type HistoryEntry = {
  route: Route;
  visit: Visit;
  scrollTop: number;
  focusKey: string | null;
};

type FocusHooks = {
  capture: () => string | null;
  restore: (key: string | null) => void;
};

/**
 * Screen navigation with a back stack; no router library. The location hash
 * mirrors the current screen so any screen can be opened directly while
 * developing; the back stack lives here, not in browser history.
 *
 * Mobile hosts send Back directly. Browser Back arrives as `popstate`; a
 * guard entry catches it while the launcher has a route or layer to dismiss.
 *
 * Screen changes animate through the View Transitions API, styled per
 * platform in app.css. The game screen changes at once: it is transparent
 * over the native game view.
 */
class Navigator {
  route = $state<Route>(typeof location === "undefined" ? HOME : parseHash(location.hash));
  canGoBack = $state(false);
  #history: HistoryEntry[] = [];
  #visit: Visit = {};

  get visit(): Visit { return this.#visit; }

  #handlers: { handle: (edge?: BackEdge) => boolean; layer: (() => Element | null | undefined) | undefined }[] = [];
  #guarded = false;
  #ignorePop = false;
  /** The latest screen asked for; `route` follows once a transition captures the old one. */
  #target: Route = this.route;
  #pendingScroll: number | null = null;
  #pendingFocus: string | null = null;
  #cancelScrollRestore: (() => void) | null = null;
  #focusHooks: FocusHooks | null = null;
  /** Takes the transition name back from the cover that has it; two would cancel the transition. */
  #unmarkCover: (() => void) | null = null;
  #transition: ViewTransition | null = null;
  /** Counts the transitions, so an interrupted one leaves the next one's cover alone. */
  #turn = 0;

  /** Registers controller focus capture/restore across route transitions. */
  setFocusHooks(hooks: FocusHooks | null): void {
    this.#focusHooks = hooks;
  }

  constructor() {
    $effect.root(() => {
      $effect(() => this.#writeHash(routeHash(this.route)));
    });
    if (typeof window !== "undefined") window.addEventListener("popstate", () => this.#popped());
  }

  go(route: Route, visit: Visit = {}): void {
    this.#history.push({
      route: this.#target,
      visit: this.#visit,
      scrollTop: this.#readScroll(),
      focusKey: this.#focusHooks?.capture() ?? null,
    });
    if (this.#history.length > 50) this.#history.shift();
    this.#visit = visit;
    this.#show(route, route.name === this.#target.name ? "fade" : "forward");
    this.#sync();
  }

  /** Replaces the current screen without adding a back entry (e.g. launch → game). */
  replace(route: Route, visit?: Visit): void {
    if (visit || route.name !== this.#target.name) this.#visit = visit ?? {};
    this.#show(route, "fade");
  }

  back(): void {
    const prev = this.#history.pop();
    this.#visit = prev?.visit ?? {};
    this.#show(prev?.route ?? HOME, "back", prev?.scrollTop, prev?.focusKey ?? null);
    this.#sync();
  }

  /** User Back dismisses the top layer before leaving a screen. */
  requestBack(edge?: BackEdge): boolean {
    for (let i = this.#handlers.length - 1; i >= 0; i--) {
      const { handle, layer } = this.#handlers[i]!;
      // Svelte makes a layer inert while it leaves: this Back is for what lies below.
      if (layer?.()?.closest("[inert]")) continue;
      if (handle(edge)) return true;
    }
    if (!this.#history.length) return false;
    this.back();
    return true;
  }

  /** Returns to the library and drops the back stack. */
  home(filter: LibraryFilter = "all"): void {
    this.#history = [];
    if (this.#target.name !== "library") this.#visit = {};
    this.#show({ name: "library", filter }, this.#target.name === "library" ? "fade" : "back");
    this.#sync();
  }

  #show(to: Route, motion: Motion, restoreScrollTop?: number, restoreFocusKey?: string | null): void {
    const from = this.#target;
    this.#target = to;
    this.#pendingScroll = restoreScrollTop ?? null;
    this.#pendingFocus = restoreFocusKey ?? null;
    this.#stopScrollRestore();
    // A document snapshot blocks further taps while the filter capsule slides.
    // The floating library animates its own results instead.
    const filtering = from.name === "library" && to.name === "library" &&
      typeof document !== "undefined" && document.documentElement.dataset.layout !== "split";
    if (filtering || typeof document === "undefined" || !document.startViewTransition || from.name === "game" || to.name === "game") {
      if (to.name === "game" && this.#transition) {
        landLater();
        this.#transition.skipTransition();
      }
      this.#commit();
      return;
    }
    this.#clearCover();
    const gameId = reducedMotion() ? null : sharedCover(from, to);
    const flight = gameId === null ? null : coverInFlight();
    const flying = gameId !== null && this.#markCover(gameId, true);
    const releaseMotion = claimMotion(flying ? "cover" : motion);
    // Changes asked for before the old screen is captured land together.
    const transition = document.startViewTransition(() => {
      this.#commit();
      if (flying) this.#markCover(gameId);
    });
    this.#transition = transition;
    // `ready` rejects when a newer change skips this one; the old screen is gone then.
    void transition?.ready.then(() => { if (flying && flight) resumeFlight(flight); }, () => {});
    const release = flying ? pressThrough(transition) : null;
    const turn = ++this.#turn;
    const done = () => {
      release?.();
      releaseMotion();
      // A newer transition has marked its own cover by now.
      if (turn !== this.#turn) return;
      this.#clearCover();
      this.#transition = null;
    };
    void transition?.finished.then(done, done);
  }

  #clearCover(): void {
    this.#unmarkCover?.();
    this.#unmarkCover = null;
  }

  /** Names the cover of `gameId` on screen for the transition; false if there is none. */
  #markCover(gameId: string, pressed = false): boolean {
    this.#clearCover();
    const cover = findCover(gameId, pressed);
    if (cover) this.#unmarkCover = markCover(cover);
    return !!cover;
  }

  #commit(): void {
    const scrollTop = this.#pendingScroll;
    const focusKey = this.#pendingFocus;
    this.#pendingScroll = null;
    this.#pendingFocus = null;
    this.route = this.#target;
    if (typeof document === "undefined") return;
    flushSync();
    if (scrollTop !== null) this.#restoreScroll(scrollTop);
    this.#focusHooks?.restore(focusKey);
  }

  #findScroller(): HTMLElement | null {
    if (typeof document === "undefined") return null;
    return (
      document.querySelector<HTMLElement>(".content main") ??
      document.querySelector<HTMLElement>(".content .scroll")
    );
  }

  #readScroll(): number {
    return this.#findScroller()?.scrollTop ?? 0;
  }

  #stopScrollRestore(): void {
    this.#cancelScrollRestore?.();
    this.#cancelScrollRestore = null;
  }

  #restoreScroll(target: number): void {
    this.#stopScrollRestore();
    if (target <= 0) return;
    const el = this.#findScroller();
    if (!el) return;
    el.scrollTop = target;
    if (el.scrollTop >= target - 1) return;

    // Pages that populate their list asynchronously (e.g. SaveStorage / GameStorage)
    // grow after mount; retry until the target offset is reachable or the user scrolls.
    let done = false;
    let roFrame = 0;
    const stop = () => {
      if (done) return;
      done = true;
      if (roFrame) cancelAnimationFrame(roFrame);
      mo.disconnect();
      ro?.disconnect();
      clearTimeout(timer);
      el.removeEventListener("wheel", stop);
      el.removeEventListener("touchstart", stop);
      el.removeEventListener("pointerdown", stop);
      if (this.#cancelScrollRestore === stop) this.#cancelScrollRestore = null;
    };
    const apply = () => {
      if (done) return;
      el.scrollTop = target;
      if (el.scrollTop >= target - 1) stop();
    };
    const mo = new MutationObserver(apply);
    mo.observe(el, { childList: true, subtree: true });
    let ro: ResizeObserver | undefined;
    if (typeof ResizeObserver !== "undefined") {
      ro = new ResizeObserver(() => {
        if (done) return;
        if (typeof requestAnimationFrame === "undefined") {
          apply();
          return;
        }
        if (roFrame) cancelAnimationFrame(roFrame);
        roFrame = requestAnimationFrame(() => {
          roFrame = 0;
          apply();
        });
      });
      ro.observe(el);
      if (el.firstElementChild) ro.observe(el.firstElementChild);
    }
    el.addEventListener("wheel", stop, { passive: true, once: true });
    el.addEventListener("touchstart", stop, { passive: true, once: true });
    el.addEventListener("pointerdown", stop, { passive: true, once: true });
    const timer = setTimeout(stop, 1500);
    this.#cancelScrollRestore = stop;
  }

  /**
   * Lets the current screen handle the system back gesture first; `handler`
   * returns true when it consumed the gesture. `layer` is the element the
   * handler closes, if it has a leaving transition. Returns the unregister
   * function.
   */
  onBack(handle: (edge?: BackEdge) => boolean, layer?: () => Element | null | undefined): () => void {
    const entry = { handle, layer };
    this.#handlers.push(entry);
    this.#sync();
    return () => {
      this.#handlers = this.#handlers.filter((h) => h !== entry);
      this.#sync();
    };
  }

  #writeHash(hash: string): void {
    if (location.hash !== hash) history.replaceState(history.state, "", hash || location.pathname);
  }

  #sync(): void {
    const wanted = this.#history.length > 0 || this.#handlers.length > 0;
    this.canGoBack = wanted;
    if (typeof history === "undefined" || this.#ignorePop || (inTauri && device.platform === "android")) return;
    if (wanted && !this.#guarded) {
      history.pushState({ advBackGuard: true }, "", location.href);
      this.#guarded = true;
    } else if (!wanted && this.#guarded) {
      // Let the next screen register its Back handler before removing the guard.
      void tick().then(() => {
        if (!this.#guarded || this.#history.length || this.#handlers.length) return;
        this.#guarded = false;
        this.#ignorePop = true;
        history.back();
      });
    }
  }

  #popped(): void {
    if (this.#ignorePop) {
      this.#ignorePop = false;
      this.#writeHash(routeHash(this.#target));
      this.#sync();
      return;
    }
    // The guard entry was consumed by the gesture.
    this.#guarded = false;
    this.requestBack();
    this.#sync();
    this.#writeHash(routeHash(this.#target));
  }
}

export const nav = new Navigator();
