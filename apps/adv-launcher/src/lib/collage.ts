/** Sticker geometry is deterministic. Only the user's order determines reading order. */
export type Sticker = { x: number; y: number; w: number; h: number; tilt: number; row: number };
export function variation(id: string, salt: number) {
  let h = 2166136261 ^ (salt * 7919);
  for (const c of id) h = Math.imul(h ^ c.charCodeAt(0), 16777619);
  h = Math.imul(h ^ (h >>> 13), 1274126177);
  return ((h ^ (h >>> 16)) >>> 0) / 4294967296;
}

export function stickers(
  items: readonly { id: string; ratio: number }[],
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
    let used = 0;
    while (index < items.length) {
      const item = items[index]!;
      const ratio = Math.min(3, Math.max(0.35, item.ratio || 5 / 7));
      const w = Math.sqrt(base * ratio * (tidy ? 1 : 0.82 + 0.42 * variation(item.id, 1))) * density;
      if (group.length && used + (w + 2 * border) * 0.55 > width) break;
      group.push({ id: item.id, w, h: w / ratio, ratio });
      used += w + 2 * border + gap;
      index++;
    }
    const fixed = 2 * border * group.length + gap * (group.length - 1);
    const scale = Math.min(
      index === items.length && used - gap < width * 0.8 ? 1 : 1.6,
      Math.max(1, width - fixed) / (used - gap - fixed),
    );
    const height = Math.max(...group.map((entry) => entry.h)) * scale;
    let x = 0;
    for (const [j, entry] of group.entries()) {
      const { id, ratio } = entry;
      const w = entry.w * scale,
        h = entry.h * scale;
      const tilt = tidy
        ? 0
        : (variation(id, 2) < 0.5 ? -1 : 1) * (1.8 + 3.4 * variation(id, 3)) * (ratio > 1.2 ? 0.6 : 1);
      positions.push({
        x,
        y: y + (height - h) * (tidy ? 1 : variation(id, 4)) + ((j + row) % 2 ? dy : -dy),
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
  return { positions, height: y + dy, border };
}
