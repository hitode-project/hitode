import { rowRange, variation, type stickers } from "./collage";

type Point = { x: number; y: number };

type Layout = ReturnType<typeof stickers>;

// A second gesture can finish before the first reflow does. Retain only
// running transforms and sample their eased progress without a style read.
type Flight = { animation: Animation; dx: number; dy: number; sx: number; sy: number };
const flights = new WeakMap<Element, Flight>();

/** The sticker layout already has every box. Only read the board, never
 * force a DOM measurement or start two animations for every game. */
export function settleZoom(
  grid: HTMLElement, shelf: HTMLElement, before: Layout, after: Layout,
  point: Point, rect: DOMRect, factor: number, reduced: boolean, windowResize = false,
) {
  const x = (point.x - rect.left) / factor, y = (point.y - rect.top) / factor;
  let distance = Infinity, anchor = 0;
  const edge = 2 * before.border;
  for (const [i, p] of before.positions.entries()) {
    // A card above the window can be closer to the top edge than the
    // first visible card. Anchoring to it moves the visible row away.
    if (windowResize && p.y + p.h + edge < y) continue;
    const dx = Math.max(0, p.x - x, x - p.x - p.w - edge);
    const dy = Math.max(0, p.y - y, y - p.y - p.h - edge);
    if (dx * dx + dy * dy < distance) {
      anchor = i;
      distance = dx * dx + dy * dy;
      if (!distance) break;
    }
  }
  const from = before.positions[anchor], to = after.positions[anchor];
  if (!from || !to) return;
  const border = 2 * after.border;
  const along = windowResize ? 0 : Math.max(0, Math.min(1, (y - from.y) / (from.h + edge)));
  const top = windowResize && y > 0 ? from.y - y : rect.top + factor * (from.y + along * (from.h + edge));
  if (!windowResize || shelf.scrollTop > 0) {
    shelf.scrollTop += grid.getBoundingClientRect().top + to.y + along * (to.h + border) - top;
  }
  if (reduced) return;
  const end = grid.getBoundingClientRect();
  const bottom = innerHeight + 60;
  const visible = (y: number, h: number) => y + h > -60 && y < bottom;
  const starts = rowRange(before, (-60 - rect.top) / factor, (bottom - rect.top) / factor);
  const ends = rowRange(after, -60 - end.top, bottom - end.top);
  const limit = Math.max(starts.end, ends.end);
  for (let i = Math.min(starts.start, ends.start); i < limit; i++) {
    const p = after.positions[i]!;
    const old = before.positions[i]!;
    const tile = grid.children[i];
    if (!tile) continue;
    const prior = flights.get(tile);
    const remaining = prior ? 1 - (prior.animation.effect?.getComputedTiming().progress ?? 1) : 0;
    const oldW = (old.w + edge) * factor, oldH = (old.h + edge) * factor;
    const centerX = rect.left + old.x * factor + oldW / 2 + (prior?.dx ?? 0) * remaining * factor;
    const centerY = rect.top + old.y * factor + oldH / 2 + (prior?.dy ?? 0) * remaining * factor;
    const w = oldW * (1 + ((prior?.sx ?? 1) - 1) * remaining);
    const h = oldH * (1 + ((prior?.sy ?? 1) - 1) * remaining);
    prior?.animation.cancel();
    if (!visible(centerY - h / 2, h) && !visible(end.top + p.y, p.h + border)) continue;
    const dx = centerX - end.left - p.x - (p.w + border) / 2;
    const dy = centerY - end.top - p.y - (p.h + border) / 2;
    const sx = w / (p.w + border), sy = h / (p.h + border);
    if (Math.abs(dx) + Math.abs(dy) < .5 && Math.abs(sx - 1) + Math.abs(sy - 1) < .002) continue;
    // A card wrapping across the entire window needs more time than one
    // moving only a few pixels. All cards finish within the same short beat.
    const duration = windowResize ? 300 + Math.min(140, Math.hypot(dx, dy) * .13) : 195;
    const animation = tile.animate(
      { transform: [`translate(${dx}px, ${dy}px) scale(${sx}, ${sy})`, "none"] },
      { id: "reflow", duration, easing: windowResize ? "cubic-bezier(.36,.04,.24,1)" : "cubic-bezier(.2,.8,.2,1)" },
    );
    flights.set(tile, { animation, dx, dy, sx, sy });
    animation.onfinish = animation.oncancel = () => {
      if (flights.get(tile)?.animation === animation) flights.delete(tile);
    };
  }
}

const petals = Array.from({ length: 96 }, (_, i) => {
  const a = (Math.PI * i) / 48;
  return { x: Math.cos(a), y: Math.sin(a), radius: 1 + 0.035 * Math.cos(24 * a) };
});

/** A scalloped reveal and a slightly larger, concentric paper edge. */
export function spread(
  scene: HTMLElement,
  board: HTMLElement,
  burst: HTMLElement,
  source: Point,
  motif: string,
  small: boolean,
  serial: number,
  layout: Layout,
) {
  const animations: Animation[] = [];
  const box = scene.getBoundingClientRect();
  const viewport = burst.getBoundingClientRect();
  const grid = board.getBoundingClientRect();
  const origin = { x: source.x - box.left, y: source.y - box.top };
  const radius = Math.hypot(viewport.width, viewport.height) * 1.12;
  const wave = (size: number) =>
    "polygon(" +
    petals.map((p) => {
      const r = size * p.radius;
      return `${origin.x + r * p.x}px ${origin.y + r * p.y}px`;
    }).join(",") +
    ")";
  const drawing = scene.querySelector<HTMLElement>(".drawing");
  const rim = drawing?.previousElementSibling;
  const open = (layer: Element, r: number) => layer.animate(
    { clipPath: [wave(r), wave(radius + r)] },
    { duration: 920, easing: "cubic-bezier(.38,.06,.4,1)" },
  );
  if (rim) open(rim, small ? 12 : 20);
  const reveal = drawing ? open(drawing, 0) : scene.animate([], { duration: 0 });
  // Keep the same wave timing without forcing style and layout on each card.
  const range = rowRange(layout, viewport.top - grid.top, viewport.bottom - grid.top);
  for (let i = range.start; i < range.end; i++) {
    const p = layout.positions[i]!;
    const top = grid.top + p.y, height = p.h + 2 * layout.border;
    if (top + height < viewport.top || top > viewport.bottom) continue;
    const tile = board.children[i];
    if (!tile) continue;
    const distance = Math.hypot(
      grid.left + p.x + p.w / 2 + layout.border - source.x,
      top + height / 2 - source.y,
    );
    const delay = Math.min(620, 90 + distance * (small ? 0.62 : 0.42));
    animations.push(
      tile.animate(
        [
          { scale: 1, rotate: "0deg" },
          { offset: 0.38, scale: 1.055, rotate: "-1.4deg" },
          { offset: 0.7, scale: 0.988, rotate: ".5deg" },
          { scale: 1, rotate: "0deg" },
        ],
        { duration: 460, delay, easing: "cubic-bezier(.3,.7,.4,1)" },
      ),
    );
  }
  scene.querySelectorAll(".cats i").forEach((cat, i) => {
    animations.push(
      cat.animate(
        { translate: ["0 64px", "0 0"] },
        {
          duration: 500,
          delay: 420 + Math.min(9, i) * 70,
          fill: "backwards",
          composite: "add",
          easing: "cubic-bezier(.2,1.5,.4,1)",
        },
      ),
    );
  });
  const count = small ? 9 : 14;
  burst.style.setProperty("--motif", motif);
  const frag = document.createDocumentFragment();
  const bits: { bit: HTMLElement; x: number; y: number; rot: number; duration: number; delay: number }[] = [];
  for (let k = 0; k < count; k++) {
    const random = (salt: number) => variation(`bit${serial}-${k}`, salt);
    const angle = ((k + random(1) * 0.7) / count) * Math.PI * 2;
    const distance = small ? 170 + random(2) * 260 : 330 + random(2) * 520;
    const size = small ? 30 + random(3) * 18 : 46 + random(3) * 30;
    const bit = document.createElement("i");
    Object.assign(bit.style, {
      position: "absolute",
      opacity: "0",
      width: size + "px",
      height: size + "px",
      left: source.x - viewport.left - size / 2 + "px",
      top: source.y - viewport.top - size / 2 + "px",
      background: "var(--motif) center/contain no-repeat",
    });
    frag.append(bit);
    bits.push({
      bit,
      x: Math.cos(angle) * distance,
      y: Math.sin(angle) * distance + 46,
      rot: (random(4) - 0.5) * 300,
      duration: 850 + random(5) * 350,
      delay: random(6) * 90,
    });
  }
  burst.append(frag);
  for (const { bit, x, y, rot, duration, delay } of bits) {
    animations.push(
      bit.animate(
        [
          { opacity: 0, transform: "translate(0,0) rotate(0deg) scale(.2)" },
          { opacity: 1, offset: 0.14 },
          { opacity: 1, offset: 0.62 },
          { opacity: 0, transform: `translate(${x}px,${y}px) rotate(${rot}deg) scale(1)` },
        ],
        { duration, delay, easing: "cubic-bezier(.15,.6,.4,1)" },
      ),
    );
  }
  function clear() {
    for (const a of animations) a.cancel();
    burst.replaceChildren();
    burst.style.removeProperty("--motif");
  }
  return { reveal, clear };
}
