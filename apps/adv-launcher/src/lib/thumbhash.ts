// Minimal ThumbHash (https://evanw.github.io/thumbhash/) decoder for instant,
// zero-network blurred previews of remote artwork before downloading images.

const cache = new Map<string, string>();

/** Decodes a base64 ThumbHash string into RGBA pixels and dimensions. */
export function decodeThumbHash(base64: string): { w: number; h: number; rgba: Uint8ClampedArray<ArrayBuffer> } | null {
  let bytes: Uint8Array;
  try {
    const raw = atob(base64.trim());
    bytes = new Uint8Array(raw.length);
    for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
  } catch {
    return null;
  }
  if (bytes.length < 5) return null;
  const header24 = bytes[0]! | (bytes[1]! << 8) | (bytes[2]! << 16);
  const header16 = bytes[3]! | (bytes[4]! << 8);
  const lDc = (header24 & 63) / 63;
  const pDc = ((header24 >> 6) & 63) / 31.5 - 1;
  const qDc = ((header24 >> 12) & 63) / 31.5 - 1;
  const lScale = ((header24 >> 18) & 31) / 31;
  const hasAlpha = (header24 >> 23) !== 0;
  const pScale = ((header16 >> 3) & 63) / 63;
  const qScale = ((header16 >> 9) & 63) / 63;
  const isLandscape = (header16 >> 15) !== 0;
  const lx = Math.max(3, isLandscape ? (hasAlpha ? 5 : 7) : header16 & 7);
  const ly = Math.max(3, isLandscape ? header16 & 7 : hasAlpha ? 5 : 7);
  if (hasAlpha && bytes.length < 6) return null;
  const aDc = hasAlpha ? (bytes[5]! & 15) / 15 : 1;
  const aScale = hasAlpha ? (bytes[5]! >> 4) / 15 : 0;

  let acStart = hasAlpha ? 6 : 5;
  let acIndex = 0;
  const decodeChannel = (nx: number, ny: number, scale: number) => {
    const ac: number[] = [];
    for (let cy = 0; cy < ny; cy++) {
      for (let cx = cy ? 0 : 1; cx * ny < nx * (ny - cy); cx++) {
        const byte = bytes[acStart + (acIndex >> 1)] ?? 0;
        ac.push((((byte >> ((acIndex & 1) << 2)) & 15) / 7.5 - 1) * scale);
        acIndex++;
      }
    }
    return ac;
  };
  const lAc = decodeChannel(lx, ly, lScale);
  const pAc = decodeChannel(3, 3, pScale * 1.25);
  const qAc = decodeChannel(3, 3, qScale * 1.25);
  const aAc = hasAlpha ? decodeChannel(5, 5, aScale) : [];

  const ratio = lx / ly;
  const w = Math.round(ratio > 1 ? 32 : 32 * ratio);
  const h = Math.round(ratio > 1 ? 32 / ratio : 32);
  const rgba = new Uint8ClampedArray(w * h * 4);
  // The horizontal basis repeats on every row. The vertical coefficients
  // repeat across the row. Keep the calculation in double precision.
  const nx = Math.max(lx, hasAlpha ? 5 : 3);
  const ny = Math.max(ly, hasAlpha ? 5 : 3);
  const fx = new Float64Array(w * nx);
  const fy = new Float64Array(ny);
  for (let x = 0; x < w; x++) {
    for (let cx = 0; cx < nx; cx++) fx[x * nx + cx] = Math.cos((Math.PI / w) * (x + 0.5) * cx);
  }

  for (let y = 0, i = 0; y < h; y++) {
    for (let cy = 0; cy < ny; cy++) fy[cy] = Math.cos((Math.PI / h) * (y + 0.5) * cy) * 2;
    for (let x = 0; x < w; x++, i += 4) {
      const offset = x * nx;
      let l = lDc, p = pDc, q = qDc, a = aDc;
      for (let cy = 0, j = 0; cy < ly; cy++) {
        const fy2 = fy[cy]!;
        for (let cx = cy ? 0 : 1; cx * ly < lx * (ly - cy); cx++, j++) {
          l += lAc[j]! * fx[offset + cx]! * fy2;
        }
      }
      for (let cy = 0, j = 0; cy < 3; cy++) {
        const fy2 = fy[cy]!;
        for (let cx = cy ? 0 : 1; cx < 3 - cy; cx++, j++) {
          const f = fx[offset + cx]! * fy2;
          p += pAc[j]! * f;
          q += qAc[j]! * f;
        }
      }
      if (hasAlpha) {
        for (let cy = 0, j = 0; cy < 5; cy++) {
          const fy2 = fy[cy]!;
          for (let cx = cy ? 0 : 1; cx < 5 - cy; cx++, j++) {
            a += aAc[j]! * fx[offset + cx]! * fy2;
          }
        }
      }
      const b = l - (2 / 3) * p;
      const r = (3 * l - b + q) / 2;
      const g = r - q;
      rgba[i] = Math.max(0, Math.min(255, Math.round(r * 255)));
      rgba[i + 1] = Math.max(0, Math.min(255, Math.round(g * 255)));
      rgba[i + 2] = Math.max(0, Math.min(255, Math.round(b * 255)));
      rgba[i + 3] = Math.max(0, Math.min(255, Math.round(a * 255)));
    }
  }
  return { w, h, rgba };
}

/** Renders a base64 ThumbHash to a tiny cached PNG data URL in the browser. */
export function thumbHashDataUrl(base64: string | undefined): string | null {
  if (!base64 || typeof document === "undefined") return null;
  const hit = cache.get(base64);
  if (hit !== undefined) return hit || null;
  const decoded = decodeThumbHash(base64);
  if (cache.size >= 256) cache.delete(cache.keys().next().value!);
  if (!decoded) {
    cache.set(base64, "");
    return null;
  }
  const canvas = document.createElement("canvas");
  canvas.width = decoded.w;
  canvas.height = decoded.h;
  const ctx = canvas.getContext("2d");
  if (!ctx) return null;
  ctx.putImageData(new ImageData(decoded.rgba, decoded.w, decoded.h), 0, 0);
  const url = canvas.toDataURL("image/png");
  canvas.width = canvas.height = 0;
  cache.set(base64, url);
  return url;
}
