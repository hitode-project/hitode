/** Hues of the palettes cv1…cv12 in covers.css, for the shadow and the labels. */
const HUES = [250, 20, 165, 300, 55, 215, 350, 275, 130, 35, 190, 325];
/** Pictures scene1…scene6 in covers.css. */
const SCENES = 6;

/** The art of a game without a cover: a palette and a picture that stay the
    same for one id, so the library looks varied and never reshuffles. */
export function placeholderCover(id: string): string {
  let h = 2166136261;
  for (const ch of id) h = Math.imul(h ^ (ch.codePointAt(0) ?? 0), 16777619);
  // FNV leaves the high bits of short, similar ids alike.
  h = Math.imul(h ^ (h >>> 15), 0x85ebca6b);
  h = (h ^ (h >>> 13)) >>> 0;
  const n = h % (HUES.length * SCENES);
  return `cv${(n % HUES.length) + 1} scene${Math.floor(n / HUES.length) + 1}`;
}

/** The main hue of a placeholder made above. */
export function placeholderHue(cover: string): number | undefined {
  return HUES[Number(/^cv(\d+)/.exec(cover)?.[1]) - 1];
}
