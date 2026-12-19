import { variation } from "./collage";

type Point = { x: number; y: number };

/** Track the same point on the paper while the grid corrects its scroll offset. */
export function followScroll(scene: HTMLElement, delta: number) {
  if (!delta) return;
  const offset = parseFloat(getComputedStyle(scene).backgroundPositionY) || 0;
  for (const a of scene.getAnimations()) if (a.id === "board-scroll") a.cancel();
  scene.animate(
    { backgroundPositionY: [`${offset + delta}px`, "0px"] },
    { id: "board-scroll", duration: 340, easing: "cubic-bezier(.2,.8,.2,1)" },
  );
}

/** A scalloped reveal and a slightly larger, concentric paper edge. */
export function spread(
  scene: HTMLElement,
  board: HTMLElement,
  burst: HTMLElement,
  source: Point,
  motif: string,
  small: boolean,
  serial: number,
) {
  const animations: Animation[] = [];
  const box = scene.getBoundingClientRect();
  const viewport = burst.getBoundingClientRect();
  const origin = { x: source.x - box.left, y: source.y - box.top };
  const radius = Math.hypot(viewport.width, viewport.height) * 1.12;
  const wave = (size: number) =>
    "polygon(" +
    Array.from({ length: 192 }, (_, i) => {
      const a = (Math.PI * i) / 96,
        r = size * (1 + 0.035 * Math.cos(24 * a));
      return `${origin.x + r * Math.cos(a)}px ${origin.y + r * Math.sin(a)}px`;
    }).join(",") +
    ")";
  for (const [cls, r] of [
    [".rim", small ? 12 : 20],
    [".drawing", 0],
  ] as const) {
    const layer = scene.querySelector(cls);
    if (layer)
      animations.push(
        layer.animate(
          { clipPath: [wave(r), wave(radius + r)] },
          { duration: 920, easing: "cubic-bezier(.38,.06,.4,1)" },
        ),
      );
  }
  // Read all visible tile centers before starting any of their animations.
  const tiles = Array.from(board.children, (tile) => ({ tile, rect: tile.getBoundingClientRect() }));
  for (const { tile, rect } of tiles) {
    if (rect.bottom < viewport.top || rect.top > viewport.bottom) continue;
    const distance = Math.hypot(rect.left + rect.width / 2 - source.x, rect.top + rect.height / 2 - source.y);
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
        { duration: 500, delay: 420 + Math.min(9, i) * 70, fill: "backwards", easing: "cubic-bezier(.2,1.5,.4,1)" },
      ),
    );
  });
  const count = small ? 9 : 14;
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
      background: motif + " center/contain no-repeat",
    });
    burst.append(bit);
    const x = Math.cos(angle) * distance,
      y = Math.sin(angle) * distance + 46;
    animations.push(
      bit.animate(
        [
          { opacity: 0, transform: "translate(0,0) rotate(0deg) scale(.2)" },
          { opacity: 1, offset: 0.14 },
          { opacity: 1, offset: 0.62 },
          { opacity: 0, transform: `translate(${x}px,${y}px) rotate(${(random(4) - 0.5) * 300}deg) scale(1)` },
        ],
        { duration: 850 + random(5) * 350, delay: random(6) * 90, easing: "cubic-bezier(.15,.6,.4,1)" },
      ),
    );
  }
  return () => {
    for (const a of animations) a.cancel();
    burst.replaceChildren();
  };
}
