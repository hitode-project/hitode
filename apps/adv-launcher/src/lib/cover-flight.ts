import { EASE, MOTION } from "./motion";
import { shown } from "./overlay";
import { reducedMotion } from "./reflow";

// The way of a cover and its title through a launch: they fly from the library to the launch
// screen and back (a shared element of the view transition, see
// nav.svelte.ts), and the launch screen then dissolves over the game.

const NAME = "view-transition-name";

/**
 * The cover of `gameId` the user is looking at, among the elements marked with
 * `data-cover`. `pressed`: a press on this screen may have been on the cover.
 */
export function findCover(gameId: string, pressed: boolean): HTMLElement | null {
  let best: HTMLElement | null = null;
  let score = 0;
  for (const el of document.querySelectorAll<HTMLElement>(`[data-cover="${CSS.escape(gameId)}"]`)) {
    const r = el.getBoundingClientRect();
    const width = Math.min(r.right, innerWidth) - Math.max(r.left, 0);
    const height = Math.min(r.bottom, innerHeight) - Math.max(r.top, 0);
    if (width <= 0 || height <= 0 || el.checkVisibility?.({ visibilityProperty: true }) === false) continue;
    // A dialog lies above the page; then the cover under the pointer counts,
    // then the large one of the details, and at last the size.
    const rank = [el.closest("[role=dialog]"), pressed && el.matches(":hover"), el.classList.contains("hero")]
      .reduce((sum, yes, i) => sum + (yes ? 4 >> i : 0), 0);
    const value = rank * 1e9 + width * height;
    if (value > score) [best, score] = [el, value];
  }
  return best;
}

/** The title shown beside `cover`: the nearest element for the same game marked with `data-title`. */
function titleOf(cover: HTMLElement): HTMLElement | null {
  const selector = `[data-title="${CSS.escape(cover.dataset.cover ?? "")}"]`;
  // A card of the grid has no such title; the one of the details is not its own.
  for (let el = cover.parentElement, i = 0; el && i < 5; el = el.parentElement, i++) {
    const title = el.querySelector<HTMLElement>(selector);
    // The two screens break a long title differently; such a pair only blurs.
    if (title) return title.clientHeight < parseFloat(getComputedStyle(title).fontSize) * 2 ? title : null;
  }
  return null;
}

/** Names `cover` and its title for the next capture; returns how to take the names back. */
export function markCover(cover: HTMLElement): () => void {
  cover.style.setProperty(NAME, "cover");
  const title = titleOf(cover);
  if (title) {
    title.style.setProperty(NAME, "title");
    // Only as wide as its words, so both pictures of the title have the same shape.
    title.style.width = "fit-content";
    title.style.maxWidth = "100%";
    if (getComputedStyle(title).textAlign === "center") title.style.marginInline = "auto";
  }
  return () => {
    cover.style.removeProperty(NAME);
    for (const property of [NAME, "width", "max-width", "margin-inline"]) title?.style.removeProperty(property);
  };
}

const FLYING = ["cover", "title"] as const;
/** Matches the duration of the groups in app.css. */
const FLIGHT = 420;

interface Place {
  transform: string;
  width: string;
  height: string;
}

interface Flight {
  places: Partial<Record<(typeof FLYING)[number], Place>>;
  /** How far the crossfade of the screens is, from 0 to 1. */
  mix: number;
}

const group = (name: string) => `::view-transition-group(${name})`;

function transitionAnimations(pseudo: string): Animation[] {
  return document.getAnimations().filter((a) => (a.effect as KeyframeEffect | null)?.pseudoElement === pseudo);
}

/** Where the cover was when a press ended its flight, for the screen change that press may ask for. */
let interrupted: Flight | null = null;

/**
 * While a view transition runs, the browser gives every press to the root
 * element. Ends the transition on a press and hands it to what is really
 * there, so 取消 works while the cover still flies. Returns the unregister
 * function.
 */
export function pressThrough(transition: ViewTransition): () => void {
  const root = document.documentElement;
  const press = (event: MouseEvent) => {
    // The second half of a double click was meant for the old screen.
    if (event.target !== root || event.detail > 1) return;
    interrupted = coverInFlight();
    transition.skipTransition();
    document.elementFromPoint(event.clientX, event.clientY)?.closest<HTMLElement>("button, a, label, input, select")?.click();
    interrupted = null;
  };
  root.addEventListener("click", press);
  return () => root.removeEventListener("click", press);
}

/** Where the flying cover and title are right now; null if they are not in the air. */
export function coverInFlight(): Flight | null {
  if (interrupted) return interrupted;
  const places: Flight["places"] = {};
  for (const name of FLYING) {
    if (!transitionAnimations(group(name)).some((a) => a.playState === "running")) continue;
    const { transform, width, height } = getComputedStyle(document.documentElement, group(name));
    places[name] = { transform, width, height };
  }
  if (!places.cover) return null;
  const screens = transitionAnimations("::view-transition-new(root)")[0];
  return { places, mix: screens?.effect?.getComputedTiming().progress ?? 1 };
}

/** The user turned around in the middle: once the transition back is ready, start it from `flight`. */
export function resumeFlight({ mix, places }: Flight): void {
  for (const name of FLYING) {
    const place = places[name];
    if (!place) continue;
    const running = transitionAnimations(group(name));
    if (!running.length) continue;
    // The browser may write its own keyframes again, so another animation takes
    // their place. It ends at the style of the group: the new position.
    for (const animation of running) animation.cancel();
    document.documentElement.animate([{ ...place, offset: 0 }], { duration: FLIGHT, easing: EASE.glide, pseudoElement: group(name) });
  }
  for (const side of ["old", "new"]) {
    for (const animation of transitionAnimations(`::view-transition-${side}(root)`)) {
      const { duration } = animation.effect!.getComputedTiming();
      animation.currentTime = (1 - mix) * Number(duration);
    }
  }
}

let landing: Flight | null = null;

/** The game started while the cover is in the air: `dissolve` lets it land. */
export function landLater(): void {
  landing = coverInFlight();
}

/**
 * Keeps a copy of a leaving screen above the next one and dissolves it. The
 * game screen is transparent over the native view, which no view transition
 * can capture.
 */
export function dissolve(screen: HTMLElement): void {
  if (reducedMotion()) return;
  const curtain = screen.cloneNode(true) as HTMLElement;
  curtain.inert = true;
  curtain.setAttribute("aria-hidden", "true");
  curtain.style.cssText = "position: fixed; inset: 0; z-index: 1000; pointer-events: none";
  document.body.append(curtain);
  // Its entrance has been seen already.
  for (const animation of curtain.getAnimations({ subtree: true })) {
    if (Number.isFinite(animation.effect?.getComputedTiming().endTime)) animation.finish();
  }
  for (const name of FLYING) {
    const el = curtain.querySelector<HTMLElement>(`[data-${name}]`);
    if (!el) continue;
    // Nobody shall take the copy for a cover of the next screen.
    delete el.dataset[name];
    el.style.removeProperty(NAME);
    const from = landing?.places[name];
    if (!from) continue;
    const to = el.getBoundingClientRect();
    const { e, f } = new DOMMatrix(from.transform);
    const size = `scale(${parseFloat(from.width) / to.width}, ${parseFloat(from.height) / to.height})`;
    el.style.transformOrigin = "0 0";
    el.animate([{ transform: `translate(${e - to.left}px, ${f - to.top}px) ${size}` }, { transform: "none" }], { duration: MOTION.panel, easing: EASE.glide });
  }
  landing = null;
  // The host hides a web view that shows nothing.
  const release = shown(curtain);
  const done = () => {
    release();
    curtain.remove();
  };
  curtain.animate([{ opacity: 1 }, { opacity: 0 }], { duration: MOTION.panel, easing: EASE.glide, fill: "forwards" })
    .finished.then(done, done);
}
