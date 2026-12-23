// The light a cover throws on the ground around it, painted on a small canvas
// that the page stretches. It never reads a pixel of the cover, so it also
// works where the web view denies access to those.

import { glowPixels, resolveColors, type Glow, type Rgb } from "./smooth-field.ts";

export interface Box { x: number; y: number; width: number; height: number }

/** Wide art melts into the ground; everything else stays a card with clear edges. */
export const MELT_RATIO = 1.2;

/**
 * Where the cover goes on a stage of `width` by `height`. Art is never cropped,
 * and never larger than one and a half times its own pixels.
 */
export function coverBox(width: number, height: number, ratio: number, natural = Infinity): Box & { melts: boolean } {
  const melts = ratio > MELT_RATIO;
  const margin = Math.max(24, height * .055);
  const w = Math.min(
    natural * 1.5,
    melts ? Math.min(width * .62, height * ratio) : Math.min(width * .42, (height - 2 * margin) * ratio),
  );
  const h = w / ratio;
  // Wide art fills the top right corner and is mirrored below, as by water.
  if (melts) return { x: width - w, y: 0, width: w, height: h, melts };
  return { x: width - Math.max(margin, width * .075) - w, y: (height - h) / 2, width: w, height: h, melts };
}

/** The canvas reaches this far beyond the stage on each side, where its light runs out. */
export const BLEED = .12;
const COLUMNS = 200;

type Surface = { canvas: HTMLCanvasElement; ctx: CanvasRenderingContext2D };
function surface(canvas: HTMLCanvasElement, width: number, height: number): Surface | null {
  canvas.width = width;
  canvas.height = height;
  const ctx = canvas.getContext("2d");
  if (!ctx) return null;
  ctx.imageSmoothingQuality = "high";
  return { canvas, ctx };
}

/** Blurs by averaging four shifted copies per step; `filter` is missing in older WebKit. */
function blur(target: Surface, steps: number[]): void {
  const { canvas, ctx } = target;
  const spare = surface(document.createElement("canvas"), canvas.width, canvas.height);
  if (!spare) return;
  let from = target, to = spare;
  for (const d of steps.length % 2 ? [...steps, .5] : steps) {
    to.ctx.clearRect(0, 0, canvas.width, canvas.height);
    to.ctx.globalCompositeOperation = "lighter";
    to.ctx.globalAlpha = .25;
    for (const [x, y] of [[-d, -d], [d, -d], [-d, d], [d, d]] as const) to.ctx.drawImage(from.canvas, x, y);
    [from, to] = [to, from];
  }
  ctx.globalCompositeOperation = "source-over";
  ctx.globalAlpha = 1;
  spare.canvas.width = 0;
}

function shine({ canvas, ctx }: Surface, tones: readonly Rgb[], area: Omit<Glow, "width" | "height">): void {
  const { width, height } = canvas;
  const image = ctx.createImageData(width, height);
  image.data.set(glowPixels(tones, { width, height, ...area }));
  ctx.putImageData(image, 0, 0);
}

export interface Light {
  stage: { width: number; height: number };
  box: Box & { melts: boolean };
  /** Nine colors, row by row, as `CoverPalette.glow` gives them. */
  colors: string[];
  image: HTMLImageElement | undefined;
}

export function paintLight(canvas: HTMLCanvasElement, { stage, box, colors, image }: Light): void {
  const scale = COLUMNS / (stage.width * (1 + 2 * BLEED));
  const rows = Math.round(stage.height * (1 + 2 * BLEED) * scale);
  const out = surface(canvas, COLUMNS, rows);
  if (!out || !(rows > 0)) return;
  const x = (box.x + stage.width * BLEED) * scale, y = (box.y + stage.height * BLEED) * scale;
  const w = box.width * scale, h = box.height * scale;

  // Each ninth of the cover lights its own side.
  const grow = 5;
  const tones = resolveColors(colors);
  if (tones) shine(out, tones, { x: x - grow, y: y - grow, w: w + 2 * grow, h: h + 2 * grow, sigma: 10.5 });
  if (!box.melts || !image?.naturalWidth) return;

  // Wide art goes on past its edges as its own mirror image, ever softer.
  const spill = surface(document.createElement("canvas"), COLUMNS, rows);
  const mask = surface(document.createElement("canvas"), COLUMNS, rows);
  if (!spill || !mask) return;
  for (const i of [-1, 0, 1]) for (const j of [-1, 0, 1]) {
    spill.ctx.setTransform(i ? -1 : 1, 0, 0, j ? -1 : 1, x + i * w + (i ? w : 0), y + j * h + (j ? h : 0));
    spill.ctx.drawImage(image, 0, 0, w, h);
  }
  spill.ctx.resetTransform();
  blur(spill, [.6, 1.2, 1.8, 2.4]);
  shine(mask, Array<Rgb>(9).fill([0, 0, 0]), { x: x + 1, y: -60, w: w + 80, h: y + h + 60 + rows * .14, sigma: 9 });
  spill.ctx.globalCompositeOperation = "destination-in";
  spill.ctx.drawImage(mask.canvas, 0, 0);
  out.ctx.drawImage(spill.canvas, 0, 0);
  spill.canvas.width = mask.canvas.width = 0;
}
