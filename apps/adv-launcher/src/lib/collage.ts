/** Sticker geometry is deterministic. Only the user's order determines reading order. */
export type Sticker = { x: number; y: number; w: number; h: number; tilt: number; row: number };
export function variation(id: string, salt: number) {
  let h = 2166136261 ^ (salt * 7919);
  for (const c of id) h = Math.imul(h ^ c.charCodeAt(0), 16777619);
  h = Math.imul(h ^ (h >>> 13), 1274126177);
  return ((h ^ (h >>> 16)) >>> 0) / 4294967296;
}

/** Stable across layout widths, aspect ratio updates and zoom levels. */
export function stickerTraits(id: string) {
  return {
    area: 0.82 + 0.42 * variation(id, 1),
    tilt: (variation(id, 2) < 0.5 ? -1 : 1) * (1.8 + 3.4 * variation(id, 3)),
    offset: variation(id, 4),
  };
}

export function stickers(
  items: readonly { id: string; ratio: number; traits?: ReturnType<typeof stickerTraits> }[],
  width: number,
  small: boolean,
  tidy: boolean,
  recent: boolean,
  caption: boolean,
  density = 1,
) {
  const border = small ? 4 : 6;
  const gap = tidy ? (small ? 12 : 22) : small ? -2 : -9;
  const dy = tidy ? 0 : small ? 9 : 21;
  const positions: Sticker[] = [];
  const rows: { start: number; top: number; bottom: number }[] = [];
  let y = dy,
    index = 0,
    row = 0;
  while (index < items.length) {
    const base = tidy
      ? small
        ? 13600
        : 29500
      : recent
        ? (small ? [21000, 15500, 12500] : [46000, 32000, 25000])[Math.min(row, 2)]!
        : small
          ? 14500
          : 29000;
    const group = [];
    let used = 0, tallest = 0;
    while (index < items.length) {
      const item = items[index]!;
      const ratio = Math.min(3, Math.max(0.35, item.ratio || 5 / 7));
      const traits = tidy ? undefined : item.traits ?? stickerTraits(item.id);
      const w = Math.sqrt(base * ratio * (traits?.area ?? 1)) * density;
      if (group.length && used + (w + 2 * border) * 0.55 > width) break;
      const h = w / ratio;
      tallest = Math.max(tallest, h);
      group.push({ traits, w, h, ratio });
      used += w + 2 * border + gap;
      index++;
    }
    const fixed = 2 * border * group.length + gap * (group.length - 1);
    const scale = Math.min(
      index === items.length && used - gap < width * 0.8 ? 1 : 1.6,
      Math.max(1, width - fixed) / (used - gap - fixed),
    );
    const height = tallest * scale;
    rows.push({ start: positions.length, top: y - dy, bottom: y + height + dy + 2 * border });
    let x = 0;
    for (const [j, entry] of group.entries()) {
      const { traits, ratio } = entry;
      const w = entry.w * scale,
        h = entry.h * scale;
      const tilt = (traits?.tilt ?? 0) * (ratio > 1.2 ? 0.6 : 1);
      positions.push({
        x,
        y: y + (height - h) * (traits?.offset ?? 1) + ((j + row) % 2 ? dy : -dy),
        w,
        h,
        tilt,
        row,
      });
      x += w + 2 * border + gap;
    }
    y += height + 2 * border + (caption ? 26 : 0) + (small ? 16 : 32);
    row++;
  }
  return { positions, rows, height: y + dy, border };
}

/** Individual stickers can overlap or alternate in height. Only the
 * conservative row bounds are ordered, so search those and refine per card. */
export function rowRange(layout: ReturnType<typeof stickers>, top: number, bottom: number) {
  const { rows, positions } = layout;
  let lo = 0, hi = rows.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (rows[mid]!.bottom < top) lo = mid + 1;
    else hi = mid;
  }
  const start = rows[lo]?.start ?? positions.length;
  while (lo < rows.length && rows[lo]!.top <= bottom) lo++;
  return { start, end: rows[lo]?.start ?? positions.length };
}

/** Equivalent repeat position in (-height, 0], so the first tile always
 * covers the start of the sheet, even after a multi-page correction. */
export function paperOffset(delta: number, height: number) {
  const remainder = delta % height;
  return remainder > 0 ? remainder - height : remainder || 0;
}

/** Discrete sticker density stops (~1.24x geometric steps; 1 is standard). */
export const COLLAGE_GEARS = [0.65, 0.8, 1, 1.25, 1.55] as const;
export const COLLAGE_GEAR_LABELS = ["XS", "S", "M", "L", "XL"] as const;

const END_STEP = Math.log(COLLAGE_GEARS[1] / COLLAGE_GEARS[0]);

/** Continuous fractional gear index for a positive density `scale`. */
export function scaleToGear(scale: number): number {
  if (!(scale > 0) || !Number.isFinite(scale)) return 2;
  const last = COLLAGE_GEARS.length - 1;
  if (scale <= COLLAGE_GEARS[0]) return Math.log(scale / COLLAGE_GEARS[0]) / END_STEP;
  if (scale >= COLLAGE_GEARS[last]!) return last + Math.log(scale / COLLAGE_GEARS[last]!) / END_STEP;
  for (let i = 0; i < last; i++) {
    const lo = COLLAGE_GEARS[i]!,
      hi = COLLAGE_GEARS[i + 1]!;
    if (scale <= hi) return i + Math.log(scale / lo) / Math.log(hi / lo);
  }
  return 2;
}

/** Effective density scale at fractional gear `g`. */
export function gearToScale(g: number): number {
  const last = COLLAGE_GEARS.length - 1;
  if (g <= 0) return COLLAGE_GEARS[0] * Math.exp(g * END_STEP);
  if (g >= last) return COLLAGE_GEARS[last]! * Math.exp((g - last) * END_STEP);
  const i = Math.floor(g);
  const lo = COLLAGE_GEARS[i]!,
    hi = COLLAGE_GEARS[i + 1]!;
  return lo * (hi / lo) ** (g - i);
}

/** Index in `COLLAGE_GEARS` closest to `scale` in logarithmic space. */
export function collageGearIndex(scale: number): number {
  return Math.min(COLLAGE_GEARS.length - 1, Math.max(0, Math.round(scaleToGear(scale))));
}

/** Snaps any persisted `stickerScale` to its nearest discrete gear. */
export function snapCollageScale(scale: number): number {
  return COLLAGE_GEARS[collageGearIndex(scale)]!;
}
