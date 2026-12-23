import { MediaQuery } from "svelte/reactivity";
import { MOTION } from "./motion";

/** The system's reduced motion setting; `current` is reactive. */
export const reduced = new MediaQuery("(prefers-reduced-motion: reduce)");

/** The length of a transition in ms, or 0 under reduced motion. */
export function motionMs(length: keyof typeof MOTION | number): number {
  if (reduced.current) return 0;
  return typeof length === "number" ? length : MOTION[length];
}
