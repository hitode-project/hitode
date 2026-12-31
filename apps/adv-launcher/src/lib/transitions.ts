import { cubicIn, cubicOut } from "svelte/easing";
import type { TransitionConfig } from "svelte/transition";
import { motionMs } from "./reduced-motion";

// Shared transitions. Leaving is shorter than arriving, so a closed layer never
// keeps the user waiting. Use them with `transition:`, not as an `in:`/`out:`
// pair: only then does a layer that is reopened while it leaves, or closed
// while it arrives, turn around where it is.

/** Svelte asks for the configuration of each direction as it begins. */
function directed(config: (leaving: boolean) => TransitionConfig): () => TransitionConfig {
  return ((options?: { direction: "in" | "out" }) => config(options?.direction === "out")) as () => TransitionConfig;
}

/** The shade behind a dialog or a sheet. */
export function veil(_node: Element) {
  return directed((leaving) => ({ duration: motionMs(leaving ? "fast" : "base"), css: (t) => `opacity: ${t}` }));
}

/** A dialog. A native one takes its backdrop along. */
export function pop(node: Element) {
  let shade: Animation | undefined;
  return directed((leaving) => {
    const duration = motionMs(leaving ? "fast" : "base");
    if (duration && node instanceof HTMLDialogElement) {
      const opacity = shade ? getComputedStyle(node, "::backdrop").opacity : leaving ? 1 : 0;
      shade?.cancel();
      shade = node.animate([{ opacity }, { opacity: leaving ? 0 : 1 }], { duration, fill: "both", pseudoElement: "::backdrop" });
    }
    return {
      duration,
      easing: leaving ? cubicIn : cubicOut,
      css: (t, u) => `opacity: ${t}; transform: translateY(${u * 6}px) scale(${1 - u * 0.02})`,
    };
  });
}

/** A sheet at the bottom of the window. */
export function sink(_node: Element) {
  return directed((leaving) => ({
    duration: motionMs(leaving ? "base" : "panel"),
    easing: leaving ? cubicIn : cubicOut,
    css: (_t, u) => `transform: translateY(${u * 100}%)`,
  }));
}

/** Content of a stack that opens its own space and closes it again: banners, list rows. */
export function unfold(node: Element) {
  // Measured once, at rest; a reversal keeps these lengths.
  const style = getComputedStyle(node);
  const length = (name: string) => parseFloat(style.getPropertyValue(name)) || 0;
  // The gap beside the element closes with it.
  const gap = node.parentElement ? parseFloat(getComputedStyle(node.parentElement).rowGap) || 0 : 0;
  const height = node.getBoundingClientRect().height;
  const sides = ["padding-top", "padding-bottom", "margin-top", "border-top-width", "border-bottom-width"]
    .map((name) => [name, length(name)] as const);
  const below = length("margin-bottom");
  return directed((leaving) => ({
    duration: motionMs(leaving ? "base" : "medium"),
    easing: cubicOut,
    css: (t, u) =>
      `overflow: hidden; box-sizing: border-box; min-height: 0; height: ${t * height}px; opacity: ${t};` +
      sides.map(([name, value]) => `${name}: ${t * value}px;`).join("") +
      `margin-bottom: ${t * below - u * gap}px;`,
  }));
}

/** An inline disclosure in the card presets. Plain forms stay instantaneous. */
export function expand(node: Element) {
  return node.ownerDocument.documentElement.dataset.panels === "cards"
    ? unfold(node)
    : { duration: 0 };
}
