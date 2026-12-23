import { EASE, MOTION } from "./motion";
import { reduced } from "./reduced-motion";

type Box = { x: number; y: number; w: number; h: number };

const box = (el: HTMLElement): Box => ({ x: el.offsetLeft, y: el.offsetTop, w: el.offsetWidth, h: el.offsetHeight });
const mix = (from: number, to: number, t: number) => from + (to - from) * t;

/**
 * Slides the thumb of a segmented control to the newly selected option.
 * Attach it to the control: its options are its children, the selected one
 * has the class `on` and draws the thumb as its `::before`, behind the
 * labels. At rest nothing is measured, so wrapping and resizing need no care.
 */
export function segGlide(control: HTMLElement): () => void {
  const selected = () => control.querySelector<HTMLElement>(":scope > .on");
  let current = selected();
  let flight: { animation: Animation; from: Box; to: Box } | undefined;

  const observer = new MutationObserver(() => {
    const next = selected();
    if (next === current) return;
    const last = current;
    current = next;
    let from = last?.isConnected ? box(last) : undefined;
    if (flight && from) {
      // Turn around in the middle of a slide.
      const t = flight.animation.effect?.getComputedTiming().progress;
      if (t != null && flight.animation.playState === "running") {
        const { from: a, to: b } = flight;
        from = { x: mix(a.x, b.x, t), y: mix(a.y, b.y, t), w: mix(a.w, b.w, t), h: mix(a.h, b.h, t) };
      }
    }
    flight?.animation.cancel();
    flight = undefined;
    if (!next || !from || !from.w || reduced.current) return;
    const to = box(next);
    const animation = next.animate(
      [
        { transform: `translate(${from.x - to.x}px, ${from.y - to.y}px)`, width: `${from.w}px`, height: `${from.h}px` },
        { transform: "none", width: `${to.w}px`, height: `${to.h}px` },
      ],
      { duration: MOTION.slow, easing: EASE.glide, pseudoElement: "::before" },
    );
    flight = { animation, from, to };
  });
  observer.observe(control, { attributes: true, attributeFilter: ["class"], childList: true, subtree: true });
  return () => observer.disconnect();
}
