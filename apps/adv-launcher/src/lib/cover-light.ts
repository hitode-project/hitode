// The light a cover throws on the ground around it, painted on a small canvas
// that the page stretches. It never reads a pixel of the cover, so it also
// works where the web view denies access to those.

import { rayPixels, type Ray } from "./scene-field.ts";

export interface Box { x: number; y: number; width: number; height: number }

/** Wide art melts into the ground; everything else stays a card with clear edges. */
export const MELT_RATIO = 1.2;

/**
 * Media query where Immersive mode renders its full-height stage rather than
 * falling back to a framed card. Shared with the launch transition screen.
 */
export const IMMERSIVE_STAGE_MEDIA =
  "(min-width: 860px) and (min-height: 560px), (min-width: 621px) and (min-height: 960px) and (max-aspect-ratio: 5/6)";

/**
 * Picks the artwork URL for Immersive mode: full-stage layouts (`large`) prefer
 * `immersiveUrl`, while compact/phone card fallbacks (`!large`) return to the
 * original `coverUrl` so portrait box covers fill the card slot cleanly.
 */
export function immersiveArtUrl(
  game: { coverUrl?: string | undefined; immersiveUrl?: string | undefined },
  large: boolean,
): string | undefined {
  return large ? (game.immersiveUrl ?? game.coverUrl) : (game.coverUrl ?? game.immersiveUrl);
}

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

/** A 4:3 to 7:5 landscape tablet (such as iPad 1024x768, 1180x820, 1366x1024). */
export const isCompactLandscape = (width: number, height: number) =>
  !isUpright(width, height) && height > 0 && width < height * 1.48;

/** Room the words need: beside the cover, and below it on an upright screen. */
const WORDS_WIDTH = 400, WORDS_HEIGHT = 400;

/**
 * Ideal aspect ratio for a wide Immersive hero artwork on a screen of `width`
 * by `height`, filling the right-side hero stage down to the cover strip with
 * zero cropping and zero intrusion into the left copy column.
 */
export function idealImmersiveRatio(width: number, height: number): number {
  const rawW = width || 1920;
  const rawH = height || 1080;
  if (isUpright(rawW, rawH)) {
    const w = Math.max(rawW, 621);
    const h = Math.max(rawH, 960);
    const shelf = shelfHeight(w, h);
    const room = Math.max(240, Math.min(h * .56, h - shelf - WORDS_HEIGHT));
    return Math.round(Math.min(2, Math.max(1.25, w / room)) * 100) / 100;
  }
  const w = Math.max(rawW, 860);
  const h = Math.max(rawH, 560);
  const shelf = shelfHeight(w, h);
  const tablet = isCompactLandscape(w, h);
  const floor = h - shelf;
  const hMax = shelf ? floor + shelf * .15 : h;
  const wordsMin = tablet ? Math.min(WORDS_WIDTH, Math.max(336, w * .34)) : WORDS_WIDTH;
  const span = tablet ? .72 : shelf ? .69 : .64;
  const overlap = tablet ? .87 : shelf ? .94 : 1;
  const artW = Math.min(w * span, (w - wordsMin) / overlap);
  return Math.round(Math.min(2, Math.max(1.22, artW / hMax)) * 100) / 100;
}

/**
 * Where the cover goes on a stage of `width` by `height`.
 * Framed covers never crop and grow at most 1.5× their natural pixels.
 * Wide melting art (`ratio > MELT_RATIO`) fills the right-side hero stage down
 * to the cover strip — matching 4:3/3:2 key art without cropping and gently
 * center-cropping wider 16:9 banners horizontally (at most ~14% per side) so
 * they never hang in the top-right corner or intrude into the left copy column.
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
  const tablet = isCompactLandscape(width, height);
  if (melts) {
    const hMax = shelf ? floor + shelf * .15 : height;
    const wordsMin = tablet ? Math.min(WORDS_WIDTH, Math.max(336, width * .34)) : WORDS_WIDTH;
    const span = tablet ? .72 : shelf ? .69 : .64;
    const overlap = tablet ? .87 : shelf ? .94 : 1;
    const maxCrop = tablet ? 1.58 : 1.38;
    const w = Math.min(
      natural * 2.5,
      width * span,
      (width - wordsMin) / overlap,
      hMax * ratio,
    );
    const h = Math.min(hMax, (w / ratio) * maxCrop);
    // Wide art fills the right side down to the strip and melts softly at its left
    // and bottom edges; words stay cleanly on the left without art intruding.
    return { x: width - w, y: 0, width: w, height: h, melts, words: width - w * overlap };
  }
  if (tablet) {
    const side = Math.max(28, width * .046);
    const topPad = Math.max(66, height * .094);
    const bottomPad = shelf ? Math.max(18, height * .026) : topPad;
    const wordsMin = Math.min(WORDS_WIDTH, Math.max(340, width * .36));
    const room = Math.max(120, floor - topPad - bottomPad);
    const w = Math.min(
      natural * 1.5,
      width * .42,
      width - side - wordsMin - 44,
      room * ratio,
    );
    const h = w / ratio;
    const x = width - side - w;
    const y = topPad + (room - h) / 2;
    return { x, y, width: w, height: h, melts, words: x };
  }
  const side = Math.max(margin, width * .075);
  const w = Math.min(
    natural * 1.5,
    width * .42,
    width - side - WORDS_WIDTH - 80,
    (floor - (shelf ? margin : 2 * margin)) * ratio,
  );
  const h = w / ratio;
  const x = width - side - w;
  const y = shelf ? Math.max(margin, (floor + margin - h) / 2) : (height - h) / 2;
  return { x, y, width: w, height: h, melts, words: x };
}

/** The canvas reaches this far beyond the stage on each side, where its light runs out. */
export const BLEED = .12;
const COLUMNS = 200;
const MELT_RAYS = [{ sigma: 7, share: .3 }, { sigma: 15, share: .45 }, { sigma: 30, share: .25 }];
/** Cards keep crisp edges; a broader, gentler aura guides the eye without forming a hard outline or bleaching halo. */
const CARD_RAYS = [{ sigma: 11, share: .16 }, { sigma: 24, share: .48 }, { sigma: 42, share: .36 }];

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

export interface Light {
  stage: { width: number; height: number };
  box: CoverBox;
  /** Eight by eight parts of the cover in OKLab, each with its own strength. */
  rays: readonly Ray[];
  /** Quiet the glow behind giant rolling typography. */
  calm?: boolean;
  image: HTMLImageElement | undefined;
}

export function paintLight(canvas: HTMLCanvasElement, { stage, box, rays, calm, image }: Light): void {
  const scale = COLUMNS / (stage.width * (1 + 2 * BLEED));
  const rows = Math.round(stage.height * (1 + 2 * BLEED) * scale);
  const out = surface(canvas, COLUMNS, rows);
  if (!out || !(rows > 0)) return;
  const x = (box.x + stage.width * BLEED) * scale, y = (box.y + stage.height * BLEED) * scale;
  const w = box.width * scale, h = box.height * scale;

  // Close by, the light has the color of the nearest part. Further out the parts run into each other.
  const pad = box.melts ? 8 : 3;
  const picture = out.ctx.createImageData(COLUMNS, rows);
  picture.data.set(rayPixels(rays, {
    width: COLUMNS, height: rows, x: x - pad, y: y - pad, w: w + 2 * pad, h: h + 2 * pad,
    falloff: box.melts ? MELT_RAYS : CARD_RAYS,
    gain: box.melts ? 2.6 : calm ? .48 : .76,
  }));
  out.ctx.putImageData(picture, 0, 0);
  if (!box.melts || !image?.naturalWidth) return;

  // Wide art goes on past its edges as its own mirror image, ever softer.
  // Above a row of covers it stops short, or they would stand in a haze.
  const reach = shelfHeight(stage.width, stage.height) ? .05 : .14;
  const spill = surface(document.createElement("canvas"), COLUMNS, rows);
  const mask = surface(document.createElement("canvas"), COLUMNS, rows);
  if (!spill || !mask) return;
  const imgRatio = image.naturalWidth / image.naturalHeight;
  const boxRatio = box.width / box.height;
  let sx = 0, sy = 0, sw = image.naturalWidth, sh = image.naturalHeight;
  if (imgRatio > boxRatio * 1.001) {
    sw = image.naturalHeight * boxRatio;
    sx = (image.naturalWidth - sw) / 2;
  } else if (boxRatio > imgRatio * 1.001) {
    sh = image.naturalWidth / boxRatio;
    sy = (image.naturalHeight - sh) / 2;
  }
  for (const i of [-1, 0, 1]) for (const j of [-1, 0, 1]) {
    spill.ctx.setTransform(i ? -1 : 1, 0, 0, j ? -1 : 1, x + i * w + (i ? w : 0), y + j * h + (j ? h : 0));
    spill.ctx.drawImage(image, sx, sy, sw, sh, 0, 0, w, h);
  }
  spill.ctx.resetTransform();
  blur(spill, [.6, 1.2, 1.8, 2.4]);
  const fade = mask.ctx.createImageData(COLUMNS, rows);
  fade.data.set(rayPixels([{ color: [0, 0, 0], strength: 1 }], {
    width: COLUMNS, height: rows, x: x + 1, y: -60, w: w + 80, h: y + h + 60 + rows * reach,
    falloff: [{ sigma: 9, share: 1 }],
  }));
  mask.ctx.putImageData(fade, 0, 0);
  spill.ctx.globalCompositeOperation = "destination-in";
  spill.ctx.drawImage(mask.canvas, 0, 0);
  out.ctx.drawImage(spill.canvas, 0, 0);
  spill.canvas.width = mask.canvas.width = 0;
}
