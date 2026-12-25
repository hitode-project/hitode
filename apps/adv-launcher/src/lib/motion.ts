/**
 * Motion tokens for Svelte transitions and the Web Animations API. The same
 * values are CSS variables in themes.css (`--motion-*`, `--ease-*`), and
 * motion.test.ts keeps the two in step.
 */
export const MOTION = {
  /** A control answering a press. */
  press: 80,
  /** Hover and color changes. */
  fast: 140,
  /** Fades, scrims, menus and small dialogs. */
  base: 180,
  /** Sheets, indicators and toasts. */
  medium: 220,
  /** Larger dialogs and content that settles in. */
  slow: 260,
  /** Side panels. */
  panel: 320,
  /** Full-screen drawers. */
  page: 360,
} as const;

export const EASE = {
  /** Moves between two resting places. */
  glide: "cubic-bezier(.22, 1, .36, 1)",
  /** Something new arrives. */
  enter: "cubic-bezier(.2, .8, .2, 1)",
  /** Arrives with a slight overshoot. */
  pop: "cubic-bezier(.2, 1.5, .4, 1)",
  /** A lively answer to the pointer. */
  bounce: "cubic-bezier(.2, 1.9, .4, 1)",
} as const;
