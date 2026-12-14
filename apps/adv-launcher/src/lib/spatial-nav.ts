/**
 * Pure geometry and input math for controller UI navigation.
 *
 * The DOM controller lives in `spatial-nav.svelte.ts`; keeping the directional
 * search, range stepping, and right-stick scroll curve here lets unit tests
 * exercise them without a browser.
 */

export type NavDirection = "up" | "down" | "left" | "right";
export type NavAction = NavDirection | "confirm" | "cancel" | "more" | "prev" | "next";

export type GamepadNavEvent =
  | { kind: "button"; deviceId: string; action: NavAction; down: boolean }
  | { kind: "scroll"; deviceId: string; x: number; y: number };

export interface Box {
  left: number;
  top: number;
  right: number;
  bottom: number;
}

export interface Candidate<T> {
  item: T;
  rect: Box;
}

const EPS = 1;
const ORTHO_WEIGHT = 2.5;
const CENTER_TIE_WEIGHT = 0.15;

/**
 * Picks the best focusable target in `dir` from `from`.
 *
 * Candidates must advance strictly along `dir`. Targets whose perpendicular
 * projection overlaps `from` (same column when moving vertically, same row
 * when moving horizontally) pay zero orthogonal gap penalty, so grids, lists,
 * and segmented bars stay aligned while still reaching off-axis controls when
 * no aligned target exists.
 */
export function findSpatialTarget<T>(
  from: Box,
  candidates: readonly Candidate<T>[],
  dir: NavDirection,
): T | null {
  const fcx = (from.left + from.right) / 2;
  const fcy = (from.top + from.bottom) / 2;
  let best: T | null = null;
  let bestScore = Infinity;

  for (const { item, rect } of candidates) {
    const ccx = (rect.left + rect.right) / 2;
    const ccy = (rect.top + rect.bottom) / 2;
    let primary: number;
    let ortho: number;
    let orthoCenter: number;

    if (dir === "up") {
      if (ccy >= fcy - EPS || rect.top >= from.top - EPS) continue;
      primary = from.top >= rect.bottom ? from.top - rect.bottom : (fcy - ccy) * 0.5;
      const overlap = Math.min(from.right, rect.right) - Math.max(from.left, rect.left);
      ortho = overlap > 0 ? 0 : Math.max(from.left - rect.right, rect.left - from.right);
      orthoCenter = Math.abs(ccx - fcx);
    } else if (dir === "down") {
      if (ccy <= fcy + EPS || rect.bottom <= from.bottom + EPS) continue;
      primary = rect.top >= from.bottom ? rect.top - from.bottom : (ccy - fcy) * 0.5;
      const overlap = Math.min(from.right, rect.right) - Math.max(from.left, rect.left);
      ortho = overlap > 0 ? 0 : Math.max(from.left - rect.right, rect.left - from.right);
      orthoCenter = Math.abs(ccx - fcx);
    } else if (dir === "left") {
      if (ccx >= fcx - EPS || rect.left >= from.left - EPS) continue;
      primary = from.left >= rect.right ? from.left - rect.right : (fcx - ccx) * 0.5;
      const overlap = Math.min(from.bottom, rect.bottom) - Math.max(from.top, rect.top);
      ortho = overlap > 0 ? 0 : Math.max(from.top - rect.bottom, rect.top - from.bottom);
      orthoCenter = Math.abs(ccy - fcy);
    } else {
      if (ccx <= fcx + EPS || rect.right <= from.right + EPS) continue;
      primary = rect.left >= from.right ? rect.left - from.right : (ccx - fcx) * 0.5;
      const overlap = Math.min(from.bottom, rect.bottom) - Math.max(from.top, rect.top);
      ortho = overlap > 0 ? 0 : Math.max(from.top - rect.bottom, rect.top - from.bottom);
      orthoCenter = Math.abs(ccy - fcy);
    }

    const score = primary + ortho * ORTHO_WEIGHT + orthoCenter * CENTER_TIE_WEIGHT;
    if (score < bestScore) {
      bestScore = score;
      best = item;
    }
  }

  return best;
}

/**
 * Steps a range input by one controller tick. Wide 0–100 sliders move in 5-unit
 * increments so adjusting volume does not take a hundred presses.
 */
export function rangeStep(
  min: number,
  max: number,
  step: number,
  value: number,
  delta: -1 | 1,
): number {
  const safeMin = Number.isFinite(min) ? min : 0;
  const safeMax = Number.isFinite(max) ? max : 100;
  const baseStep = Number.isFinite(step) && step > 0 ? step : 1;
  const stride = safeMax - safeMin >= 50 && baseStep <= 1 ? 5 : baseStep;
  const next = value + delta * stride;
  const clamped = Math.min(safeMax, Math.max(safeMin, next));
  return Math.round(clamped * 1_000_000) / 1_000_000;
}

/**
 * Computes pixels scrolled in `dtSecs` from a normalized right-stick vector
 * already rescaled past the deadzone. Quadratic speed gives fine control near
 * center and brisk scrolling at full tilt.
 */
export function scrollDelta(
  x: number,
  y: number,
  dtSecs: number,
  maxSpeedPxPerSec = 900,
): { dx: number; dy: number } {
  if (!Number.isFinite(x) || !Number.isFinite(y) || !Number.isFinite(dtSecs) || dtSecs <= 0) {
    return { dx: 0, dy: 0 };
  }
  const mag = Math.min(1, Math.hypot(x, y));
  if (mag <= 0) return { dx: 0, dy: 0 };
  const dt = Math.min(dtSecs, 0.1);
  const scale = mag * maxSpeedPxPerSec * dt;
  return { dx: x * scale, dy: y * scale };
}
