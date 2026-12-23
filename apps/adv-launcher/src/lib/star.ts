import { EASE, MOTION } from "./motion";
import { reduced } from "./reduced-motion";

/** The favourite star answering a press: it springs up when set and draws back when cleared. */
export function popStar(star: Element | null, on: boolean): void {
  if (!star || reduced.current) return;
  // A second press takes over from the size the first one left.
  const transform = getComputedStyle(star).transform;
  for (const animation of star.getAnimations()) if (animation.id === "star") animation.cancel();
  if (on) {
    star.animate([{ transform: "scale(.55) rotate(-28deg)" }, { transform: "none" }], { id: "star", duration: MOTION.page, easing: EASE.bounce });
  } else {
    star.animate([{ transform }, { transform: "scale(.78)" }, { transform: "none" }], { id: "star", duration: MOTION.base, easing: "ease-out" });
  }
}
