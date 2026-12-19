export type Crop = { x: number; y: number; w: number; h: number };
export const clamp = (value: number, min: number, max: number) => Math.max(min, Math.min(max, value));

// All coordinates are fractions of the uncropped image, so thumbnail rounding
// cannot move a crop outside the original.
export function cropBox(source: number, ratio: number, zoom: number, cx: number, cy: number): Crop {
  const w = Math.min(1, ratio / source) / zoom;
  const h = Math.min(1, source / ratio) / zoom;
  return { w, h, x: clamp(cx - w / 2, 0, 1 - w), y: clamp(cy - h / 2, 0, 1 - h) };
}
export function coverQuery(game: { title: string; vndb?: { id: string; title: string } | null }) {
  return game.vndb?.id ?? game.title.trim();
}
export function batchTargets<T extends { customCover?: string | null }>(games: T[], replace: boolean) {
  return games.filter((game) => replace || !game.customCover);
}
// A corner anchors its opposite corner. An edge anchors the opposite midpoint.
// The zoom slider represents the inverse of the longest normalized extent.
export function resizeCrop(start: Crop, source: number, handle: string, dx: number, dy: number, free: boolean) {
  const sx = handle.includes("e") ? 1 : handle.includes("w") ? -1 : 0;
  const sy = handle.includes("s") ? 1 : handle.includes("n") ? -1 : 0;
  const ax = start.x + ((1 - sx) * start.w) / 2;
  const ay = start.y + ((1 - sy) * start.h) / 2;
  const roomW = sx === 0 ? 2 * Math.min(ax, 1 - ax) : sx > 0 ? 1 - ax : ax;
  const roomH = sy === 0 ? 2 * Math.min(ay, 1 - ay) : sy > 0 ? 1 - ay : ay;
  let w = clamp(start.w + sx * dx, 0.001, roomW);
  let h = clamp(start.h + sy * dy, 0.001, roomH);
  if (free && sy === 0) {
    w = clamp(w, Math.max((0.3 * h) / source, h < 0.2 ? 0.2 : 0), Math.min((3 * h) / source, roomW));
  } else if (free && sx === 0) {
    h = clamp(h, Math.max((source * w) / 3, w < 0.2 ? 0.2 : 0), Math.min((source * w) / 0.3, roomH));
  }
  const ratio = free ? clamp((source * w) / h, 0.3, 3) : (source * start.w) / start.h;
  const fit = cropBox(source, ratio, 1, 0.5, 0.5);
  const projected = !sx
    ? h / fit.h
    : !sy
      ? w / fit.w
      : (w * fit.w * source ** 2 + h * fit.h) / ((fit.w * source) ** 2 + fit.h ** 2);
  const scale = clamp(projected, 0.2, Math.min(roomW / fit.w, roomH / fit.h));
  return { cx: ax + (sx * fit.w * scale) / 2, cy: ay + (sy * fit.h * scale) / 2, zoom: 1 / scale, ratio };
}
