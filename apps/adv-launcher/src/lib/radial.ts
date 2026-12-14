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

/**
 * The radial's diameter in points: a third of the game's height on large
 * screens, at least {@link BASE_DIAMETER} for a thumb on a phone, at most
 * 60% of the available height, and never under 188 points.
 */
export function radialDiameter(gameHeight: number, availableHeight: number): number {
  const wanted = Math.max(BASE_DIAMETER, gameHeight * GAME_SHARE);
  return Math.max(MIN_DIAMETER, Math.min(wanted, availableHeight * AVAILABLE_SHARE));
}
