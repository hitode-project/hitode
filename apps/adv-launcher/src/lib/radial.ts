/**
 * The quick radial's geometry: which of its eight slots a direction picks,
 * and how big it is drawn. Touch, pen and controller all aim through
 * {@link pickSlot}, so they agree on every boundary.
 *
 * Slots run clockwise from up: 0 is ↑, 2 is →, 4 is ↓ and 6 is ←. Aims are
 * `x` rightwards and `y` downwards, in points for fingers and in `[-1, 1]`
 * for a stick.
 */

export const SLOT_COUNT = 8;

/** Fingers within this many points of where the radial opened choose nothing. */
export const TOUCH_DEAD_ZONE = 20;
/** A stick within this deflection chooses nothing. */
export const PAD_DEAD_ZONE = 0.5;
/** How far, in degrees, the aim must pass a boundary before the choice moves on. */
export const HYSTERESIS_DEG = 10;

/** The base diameter in points, and the bounds it is scaled within. */
export const BASE_DIAMETER = 216;
const MIN_DIAMETER = 188;
/** The share of the game's height the radial takes on large screens. */
const GAME_SHARE = 0.33;
/** The most of the available height the radial may take. */
const AVAILABLE_SHARE = 0.6;

/** The direction of an aim in degrees, clockwise from up, in `[0, 360)`. */
export function angleOf(x: number, y: number): number {
  const degrees = (Math.atan2(x, -y) * 180) / Math.PI;
  return degrees < 0 ? degrees + 360 : degrees;
}

function apart(a: number, b: number): number {
  const d = Math.abs(a - b) % 360;
  return d > 180 ? 360 - d : d;
}

/**
 * The slot an aim picks: the filled slot nearest its direction, so a ring
 * with few actions gives each a wider sector. Inside `deadZone` nothing is
 * picked. The `previous` pick holds until the aim is {@link HYSTERESIS_DEG}
 * past the boundary, so a hand resting on it does not flicker.
 */
export function pickSlot(
  x: number,
  y: number,
  filled: readonly boolean[],
  deadZone: number,
  previous: number | null,
): number | null {
  if (!(Math.hypot(x, y) >= deadZone)) return null;
  const angle = angleOf(x, y);
  let best: number | null = null;
  for (let i = 0; i < SLOT_COUNT; i++) {
    if (!filled[i]) continue;
    if (best === null || apart(angle, i * 45) < apart(angle, best * 45)) best = i;
  }
  if (
    best !== null &&
    previous !== null &&
    previous !== best &&
    filled[previous] &&
    apart(angle, previous * 45) - apart(angle, best * 45) < 2 * HYSTERESIS_DEG
  ) {
    return previous;
  }
  return best;
}

/** The hub's radius as a share of the ring's: the wedges sit outside it. */
export const HUB_SHARE = 0.36;
/** Where a wedge's label sits, as a share of the ring's radius. */
export const LABEL_SHARE = 0.68;
/** Half the gap between two wedges at the rim, in degrees. */
const GAP_DEG = 0.9;

/** A point `r` from the centre in direction `deg`, clockwise from up. */
export function polar(r: number, deg: number): { x: number; y: number } {
  const a = (deg * Math.PI) / 180;
  return { x: r * Math.sin(a), y: -r * Math.cos(a) };
}

/**
 * The SVG path of slot `i`'s wedge in a ring of radius `outer` around the
 * origin, outside the hub at `inner`. The gap between wedges keeps about
 * the same width at the hub as at the rim.
 */
export function wedgePath(i: number, outer: number, inner: number): string {
  const mid = i * (360 / SLOT_COUNT);
  const half = 180 / SLOT_COUNT;
  const innerGap = (GAP_DEG * outer * 0.75) / inner;
  const p = [
    polar(outer, mid - half + GAP_DEG),
    polar(outer, mid + half - GAP_DEG),
    polar(inner, mid + half - innerGap),
    polar(inner, mid - half + innerGap),
  ].map(({ x, y }) => `${x.toFixed(2)} ${y.toFixed(2)}`);
  return `M${p[0]} A${outer} ${outer} 0 0 1 ${p[1]} L${p[2]} A${inner} ${inner} 0 0 0 ${p[3]} Z`;
}

/**
 * The filled slot whose wedge holds a point `x`, `y` from the centre of a
 * ring of radius `outer`, with `slack` points of grace past the rim.
 */
export function wedgeAt(
  x: number,
  y: number,
  outer: number,
  filled: readonly boolean[],
  slack = 12,
): number | null {
  if (Math.hypot(x, y) > outer + slack) return null;
  return pickSlot(x, y, filled, outer * HUB_SHARE, null);
}

/**
 * The radial's diameter in points: a third of the game's height on large
 * screens, at least {@link BASE_DIAMETER} for a thumb on a phone, at most
 * 60% of the available height, and never under 188 points.
 */
export function radialDiameter(gameHeight: number, availableHeight: number): number {
  const wanted = Math.max(BASE_DIAMETER, gameHeight * GAME_SHARE);
  return Math.max(MIN_DIAMETER, Math.min(wanted, availableHeight * AVAILABLE_SHARE));
}
