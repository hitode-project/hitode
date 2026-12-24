// The light a cover throws on the ground around it, painted on a small canvas
// that the page stretches. It never reads a pixel of the cover, so it also
// works where the web view denies access to those.

import { rayPixels, type Ray } from "./scene-field.ts";
import { glowPixels, resolveColors, type Glow, type Rgb } from "./smooth-field.ts";

export interface Box { x: number; y: number; width: number; height: number }

/** Wide art melts into the ground; everything else stays a card with clear edges. */
export const MELT_RATIO = 1.2;

export interface CoverBox extends Box {
  melts: boolean;
  /** Where the words beside the cover have to end. */
  words: number;
}

/**
 * The height the row of covers takes at the bottom when it runs along the whole
 * window. Only windows of 2:1 and wider are filled by art from top to bottom;
 * on everything else (televisions, laptops, tablets) wide art would leave a
 * hole below, so there every cover stands above the row instead. It depends on
 * the window alone: the row must not change from one game to the next.
 */
export function shelfHeight(width: number, height: number): number {
  if (width >= height * 2) return 0;
  return Math.min(170, Math.max(96, height * .16)) + Math.min(30, Math.max(8, height * .026));
}

/** A tall screen, as a tablet held upright: there the words go below the cover. */
export const isUpright = (width: number, height: number) => height >= width * 1.2;

/** Room the words need: beside the cover, and below it on an upright screen. */
const WORDS_WIDTH = 400, WORDS_HEIGHT = 400;

/**
 * Where the cover goes on a stage of `width` by `height`. Art is never cropped.
 * It may grow to one and a half times its own pixels, wide art to twice, as it
 * has no clear edge to give the softness away.
 */
export function coverBox(width: number, height: number, ratio: number, natural = Infinity): CoverBox {
  const melts = ratio > MELT_RATIO;
  const margin = Math.max(24, height * .055);
  const shelf = shelfHeight(width, height);
  const floor = height - shelf;
  if (isUpright(width, height)) {
    // The cover stands above the words. The header lies over wide art.
    const top = melts ? 0 : Math.max(76, height * .085);
    const room = Math.min(height * .56, floor - WORDS_HEIGHT) - top;
    const w = Math.min(natural * (melts ? 2 : 1.5), melts ? width : width * .62, room * ratio);
    return { x: melts ? width - w : (width - w) / 2, y: top, width: w, height: w / ratio, melts, words: width };
  }
  const side = Math.max(margin, width * .075);
  const w = Math.min(
    natural * (melts ? 2 : 1.5),
    melts
      ? Math.min(width * (shelf ? .66 : .62), (width - WORDS_WIDTH) / .95, (floor + shelf * .15) * ratio)
      : Math.min(width * .42, width - side - WORDS_WIDTH - 80, (floor - (shelf ? margin : 2 * margin)) * ratio),
  );
  const h = w / ratio;
  // Wide art fills the top right corner and is mirrored below, as by water.
  // Beside a row it is a little wider, and the words reach into its soft edge.
  if (melts) return { x: width - w, y: 0, width: w, height: h, melts, words: width - w * (shelf ? .95 : 1) };
  const x = width - side - w;
  const y = shelf ? Math.max(margin, (floor + margin - h) / 2) : (height - h) / 2;
  return { x, y, width: w, height: h, melts, words: x };
}

/** The canvas reaches this far beyond the stage on each side, where its light runs out. */
export const BLEED = .12;
const COLUMNS = 200;
const RAYS = [{ sigma: 7, share: .3 }, { sigma: 15, share: .45 }, { sigma: 30, share: .25 }];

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
  box: CoverBox;
  /** Nine colors, row by row, as `CoverPalette.glow` gives them. */
  colors: string[];
  /** Under the sunbeams: eight by eight parts of the cover, each with its own strength. */
  rays?: readonly Ray[] | undefined;
  image: HTMLImageElement | undefined;
}

export function paintLight(canvas: HTMLCanvasElement, { stage, box, colors, rays, image }: Light): void {
  const scale = COLUMNS / (stage.width * (1 + 2 * BLEED));
  const rows = Math.round(stage.height * (1 + 2 * BLEED) * scale);
  const out = surface(canvas, COLUMNS, rows);
  if (!out || !(rows > 0)) return;
  const x = (box.x + stage.width * BLEED) * scale, y = (box.y + stage.height * BLEED) * scale;
  const w = box.width * scale, h = box.height * scale;

  // Each ninth of the cover lights its own side.
  const grow = 5;
  const tones = rays ? null : resolveColors(colors);
  if (rays) {
    // Close by, the light has the color of the nearest part. Further out the parts run into each other.
    const picture = out.ctx.createImageData(COLUMNS, rows);
    picture.data.set(rayPixels(rays, { width: COLUMNS, height: rows, x: x - 8, y: y - 8, w: w + 16, h: h + 16, falloff: RAYS, gain: 2.6 }));
    out.ctx.putImageData(picture, 0, 0);
  } else if (tones) shine(out, tones, { x: x - grow, y: y - grow, w: w + 2 * grow, h: h + 2 * grow, sigma: 10.5 });
  if (!box.melts || !image?.naturalWidth) return;

  // Wide art goes on past its edges as its own mirror image, ever softer.
  // Above a row of covers it stops short, or they would stand in a haze.
  const reach = shelfHeight(stage.width, stage.height) ? .05 : .14;
  const spill = surface(document.createElement("canvas"), COLUMNS, rows);
  const mask = surface(document.createElement("canvas"), COLUMNS, rows);
  if (!spill || !mask) return;
  for (const i of [-1, 0, 1]) for (const j of [-1, 0, 1]) {
    spill.ctx.setTransform(i ? -1 : 1, 0, 0, j ? -1 : 1, x + i * w + (i ? w : 0), y + j * h + (j ? h : 0));
    spill.ctx.drawImage(image, 0, 0, w, h);
  }
  spill.ctx.resetTransform();
  blur(spill, [.6, 1.2, 1.8, 2.4]);
  shine(mask, Array<Rgb>(9).fill([0, 0, 0]), { x: x + 1, y: -60, w: w + 80, h: y + h + 60 + rows * reach, sigma: 9 });
  spill.ctx.globalCompositeOperation = "destination-in";
  spill.ctx.drawImage(mask.canvas, 0, 0);
  out.ctx.drawImage(spill.canvas, 0, 0);
  spill.canvas.width = mask.canvas.width = 0;
}
