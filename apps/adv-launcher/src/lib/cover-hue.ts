/** A small OKLab hue histogram, weighted toward colorful, opaque pixels. */
export function dominantHue(pixels: Uint8ClampedArray): number | undefined {
  const bins = Array<number>(36).fill(0);
  const linear = (x: number) => x <= 10 ? x / 3294.6 : ((x / 255 + 0.055) / 1.055) ** 2.4;
  for (let i = 0; i < pixels.length; i += 4) {
    const r = linear(pixels[i]!);
    const g = linear(pixels[i + 1]!);
    const b = linear(pixels[i + 2]!);
    const l = Math.cbrt(0.4122 * r + 0.5363 * g + 0.0515 * b);
    const m = Math.cbrt(0.2119 * r + 0.6807 * g + 0.1074 * b);
    const s = Math.cbrt(0.0883 * r + 0.2817 * g + 0.6300 * b);
    const x = 1.978 * l - 2.429 * m + 0.451 * s;
    const y = 0.026 * l + 0.783 * m - 0.809 * s;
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

export function coverHue(image: HTMLImageElement): number | undefined {
  canvas ??= document.createElement("canvas");
  if (canvas.height !== 24) canvas.height = 24;
  canvas.width = 24;
  const ctx = canvas.getContext("2d", { willReadFrequently: true });
  if (!ctx) return;
  try {
    ctx.drawImage(image, 0, 0, 24, 24);
    return dominantHue(ctx.getImageData(0, 0, 24, 24).data);
  } catch {
    // Some webviews can display a custom-protocol image but deny pixel access.
    return undefined;
  }
}
