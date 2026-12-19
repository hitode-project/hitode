function pixelLab(pixels: Uint8ClampedArray, i: number) {
  const linear = (x: number) => x <= 10 ? x / 3294.6 : ((x / 255 + 0.055) / 1.055) ** 2.4;
  const r = linear(pixels[i]!);
  const g = linear(pixels[i + 1]!);
  const b = linear(pixels[i + 2]!);
  const l = Math.cbrt(0.4122 * r + 0.5363 * g + 0.0515 * b);
  const m = Math.cbrt(0.2119 * r + 0.6807 * g + 0.1074 * b);
  const s = Math.cbrt(0.0883 * r + 0.2817 * g + 0.6300 * b);
  const x = 1.978 * l - 2.429 * m + 0.451 * s;
  const y = 0.026 * l + 0.783 * m - 0.809 * s;
  return { lightness: .210454 * l + .793618 * m - .004072 * s, x, y };
}

/** A small OKLab hue histogram, weighted toward colorful, opaque pixels. */
export function dominantHue(pixels: Uint8ClampedArray): number | undefined {
  const bins = Array<number>(36).fill(0);
  for (let i = 0; i < pixels.length; i += 4) {
    const { x, y } = pixelLab(pixels, i);
    const chroma = Math.hypot(x, y);
    if (chroma < 0.035) continue;
    const bin = (Math.round(Math.atan2(y, x) * 18 / Math.PI) + 36) % 36;
    bins[bin]! += chroma * pixels[i + 3]!;
  }
  // Pool adjacent hues across the zero-degree boundary as well.
  const scores = bins.map((v, i) => 2 * v + bins[(i + 35) % 36]! + bins[(i + 1) % 36]!);
  const peak = Math.max(...scores);
  return peak ? scores.indexOf(peak) * 10 : undefined;
}

// Reuse one small readback buffer for the grid. Resetting its size also
// clears the origin flag after a webview denied access to a previous image.
let canvas: HTMLCanvasElement | undefined;

function sample(image: HTMLImageElement) {
  canvas ??= document.createElement("canvas");
  if (canvas.height !== 24) canvas.height = 24;
  canvas.width = 24;
  const ctx = canvas.getContext("2d", { willReadFrequently: true });
  if (!ctx) return;
  try {
    ctx.drawImage(image, 0, 0, 24, 24);
    return ctx.getImageData(0, 0, 24, 24).data;
  } catch {
    // Some webviews can display a custom-protocol image but deny pixel access.
    return undefined;
  }
}

export function coverHue(image: HTMLImageElement): number | undefined {
  const pixels = sample(image);
  return pixels && dominantHue(pixels);
}

/** Average opaque pixels in each ninth of a 24 by 24 thumbnail in OKLab. */
export function coverPalette(pixels: Uint8ClampedArray) {
  const hue = dominantHue(pixels) ?? 250;
  const cells = Array.from({ length: 9 }, (_, cell) => {
    let l = 0, a = 0, b = 0, n = 0;
    for (let y = 0; y < 8; y++) for (let x = 0; x < 8; x++) {
      const offset = 4 * ((Math.floor(cell / 3) * 8 + y) * 24 + cell % 3 * 8 + x);
      if (pixels[offset + 3]! < 128) continue;
      const p = pixelLab(pixels, offset);
      l += p.lightness; a += p.x; b += p.y; n++;
    }
    const chroma = n ? Math.hypot(a, b) / n : 0;
    return {
      light: n ? l / n : .85, chroma,
      hue: chroma < .022 ? hue : (Math.atan2(b, a) * 180 / Math.PI + 360) % 360,
    };
  });
  const side = (k: number) => (cells[k]!.light + cells[k + 3]!.light + cells[k + 6]!.light) / 3;
  const left = side(0), right = side(2);
  const dark = (left + right) / 2 < .55;
  const gray = cells.filter(c => c.chroma > .03).length < 2;
  const colors = cells.map(c => {
    const l = dark ? .2 + .22 * c.light : gray ? .87 + .09 * c.light : .79 + .15 * Math.max(0, (c.light - .3) / .7);
    const cap = (gray ? .012 : dark ? .125 : .118) * (c.hue > 75 && c.hue < 135 ? .62 : 1);
    return `oklch(${l.toFixed(3)} ${Math.min(cap, c.chroma * 1.75 + .025).toFixed(3)} ${Math.round(c.hue)})`;
  });
  return { hue, colors, dark, gray, fromLeft: left > right };
}

const palettes = new Map<string, ReturnType<typeof coverPalette>>();
export function imagePalette(image: HTMLImageElement) {
  const key = image.currentSrc || image.src;
  const cached = palettes.get(key);
  if (cached) return cached;
  const pixels = sample(image);
  if (!pixels) return;
  const palette = coverPalette(pixels);
  if (palettes.size >= 100) palettes.delete(palettes.keys().next().value!);
  palettes.set(key, palette);
  return palette;
}
