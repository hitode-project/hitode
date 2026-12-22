// Vector illustrations adapted from the supplied Collage artwork.
// All paths are local. A scene uses a fixed viewBox width and the library's
// measured aspect ratio. The browser rasterizes it as one CSS image.
import { variation as seed } from "./collage.ts";

// ---- backdrops: one flat drawing per page, behind the stickers ----
const N2 = (v) => +v.toFixed(1),
  G = (x, y, r, k, b) =>
    `<g transform="translate(${N2(x)} ${N2(y)}) rotate(${N2(r)}) scale(${N2(k * 100) / 100})">${b}</g>`;
const PET = "M0,0 C-30,-18 -30,-62 -9,-80 L0,-69 L9,-80 C30,-62 30,-18 0,0 Z";
const sakura = (c, m) =>
  [0, 72, 144, 216, 288].map((a) => `<path d="${PET}" fill="${c}" transform="rotate(${a})"/>`).join("") +
  `<circle r="9" fill="${m}"/>` +
  [0, 72, 144, 216, 288].map((a) => `<circle r="3.4" cy="-25" fill="${m}" transform="rotate(${a})"/>`).join("");
const cloud = (c) =>
  `<g fill="${c}"><circle cx="-96" cy="-30" r="38"/><circle cx="-48" cy="-64" r="52"/><circle cx="16" cy="-92" r="64"/><circle cx="78" cy="-54" r="50"/><circle cx="122" cy="-24" r="32"/><rect x="-134" y="-46" width="288" height="46" rx="23"/></g>`;
const momiji = (c) =>
  `<g fill="${c}">${[
    [0, 82, 1],
    [42, 76, 1],
    [-42, 76, 1],
    [84, 60, 0.9],
    [-84, 60, 0.9],
    [124, 38, 0.8],
    [-124, 38, 0.8],
  ]
    .map(
      ([a, l, w]) =>
        `<path d="M0,10 C${-30 * w},-6 ${-25 * w},${-l * 0.5} 0,${-l} C${25 * w},${-l * 0.5} ${30 * w},-6 0,10 Z" transform="rotate(${a})"/>`,
    )
    .join("")}<circle r="20"/><rect x="-3.5" y="0" width="7" height="62" rx="3.5"/></g>`;
const ginkgo = (c) =>
  `<path d="M-4,74 C-5,44 -14,26 -66,-4 C-62,-44 -34,-64 -6,-62 L0,-34 L6,-62 C34,-64 62,-44 66,-4 C14,26 5,44 4,74 Z" fill="${c}" stroke="${c}" stroke-width="5" stroke-linejoin="round"/>`;
const flake = (c) =>
  `<g stroke="${c}" stroke-width="8" stroke-linecap="round" fill="none">${[0, 60, 120, 180, 240, 300].map((a) => `<path d="M0,0 V-78 M-20,-66 L0,-46 L20,-66 M-14,-36 L0,-22 L14,-36" transform="rotate(${a})"/>`).join("")}</g>`;
const bow = (c, d) =>
  `<path d="M-10,12 L-46,96 L-16,84 L0,104 L4,14 Z M10,12 L46,96 L16,84 L0,104 L-4,14 Z" fill="${d}"/><path d="M0,0 C-30,-46 -92,-58 -104,-40 C-112,-14 -112,18 -102,42 C-86,56 -30,40 0,0 C30,40 86,56 102,42 C112,18 112,-14 104,-40 C92,-58 30,-46 0,0 Z" fill="${c}"/><rect x="-19" y="-21" width="38" height="42" rx="12" fill="${d}"/>`;
const HEART = "M0,0 C-36,-14 -44,-50 -24,-62 C-11,-69 -1,-60 0,-50 C1,-60 11,-69 24,-62 C44,-50 36,-14 0,0 Z";
const clover = (c, d, four) =>
  `<path d="M0,0 C4,30 16,48 34,66" stroke="${d}" stroke-width="7" stroke-linecap="round" fill="none"/>` +
  (four ? [0, 90, 180, 270] : [-112, 0, 112])
    .map(
      (a) =>
        `<path d="${HEART}" fill="${c}" transform="rotate(${a})"/><path d="M0,-12 V-38" stroke="${d}" stroke-width="4" stroke-linecap="round" transform="rotate(${a})"/>`,
    )
    .join("");
const puff =
  Array.from(
    { length: 14 },
    (_, j) =>
      `<path d="M0,0 C-9,-18 -9,-48 0,-56 C9,-48 9,-18 0,0 Z" fill="${j % 2 ? "#ffffff" : "#f3fbf1"}" transform="rotate(${N2((j * 360) / 14)})"/>`,
  ).join("") + '<circle r="11" fill="#ffe08a"/>';
// hitode's own star: the outline is taken from the project icon (icons/source/icon-small.svg)
const STAR =
  "M11.2,-318.0 Q81.1,-381.5 119.9,-295.5 L164.3,-197.2 Q181.9,-158.1 219.1,-136.7 L285.1,-98.7 Q366.9,-51.6 300.3,15.3 L224.8,91.1 Q194.5,121.5 185.7,163.5 L161.8,279.0 Q142.6,371.4 65.3,317.2 L-11.3,263.5 Q-46.4,238.9 -89.0,244.4 L-173.9,255.4 Q-267.5,267.5 -251.5,174.5 L-231.4,57.9 Q-224.1,15.7 -242.6,-23.0 L-289.9,-121.6 Q-330.7,-206.7 -236.4,-210.6 L-143.7,-214.5 Q-100.9,-216.3 -69.1,-245.2 Z";
const woodDefs = `<clipPath id="wc"><path d="${STAR}"/></clipPath><linearGradient id="wf" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#f4d7a2"/><stop offset=".55" stop-color="#e4b677"/><stop offset="1" stop-color="#d09a5a"/></linearGradient><linearGradient id="wp" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#fdeac8"/><stop offset=".55" stop-color="#f5d6a5"/><stop offset="1" stop-color="#eac288"/></linearGradient>`;
// the side always faces down, like the icon, whatever way the star is turned
const wood = (r, pale) => {
  const side = pale ? "#cfa06a" : "#97602f",
    gr = pale ? "#c08a4e" : "#a86a33";
  return `<g transform="scale(.25)"><g fill="${side}">${[50, 40, 30, 20, 10].map((d) => `<path d="${STAR}" transform="translate(${d / 5} ${d}) rotate(${N2(r)})"/>`).join("")}</g><g transform="rotate(${N2(r)})"><path d="${STAR}" fill="url(#${pale ? "wp" : "wf"})"/><g clip-path="url(#wc)"><g transform="rotate(-22)" fill="none" stroke="${gr}">${[-268, -214, -160, -104, -50, 4, 58, 114, 170, 226].map((y, k) => `<path d="M-460,${y} C-180,${y - 44} 130,${y + 46} 460,${y - 6}" stroke-opacity="${k % 3 ? 0.26 : 0.44}" stroke-width="${k % 3 ? 6 : 10}"/>`).join("")}</g><path d="${STAR}" fill="none" stroke="#fff3d9" stroke-opacity=".85" stroke-width="26" transform="rotate(${N2(-r)}) translate(5 9) rotate(${N2(r)})"/></g></g></g>`;
};
const curl = (c) =>
  `<path d="M-30,6 C-34,-26 8,-36 16,-10 C22,12 -10,18 -10,0 C-10,-8 0,-10 3,-4" fill="none" stroke="${c}" stroke-width="9" stroke-linecap="round"/>`;
const shell = (c, d) =>
  `<path d="M0,34 C-14,30 -22,24 -20,18 C-50,4 -56,-28 -36,-42 C-20,-54 20,-54 36,-42 C56,-28 50,4 20,18 C22,24 14,30 0,34 Z" fill="${c}"/><g stroke="${d}" stroke-width="4" stroke-linecap="round" fill="none"><path d="M0,14 V-40 M-7,14 L-20,-36 M7,14 L20,-36 M-13,12 L-36,-22 M13,12 L36,-22"/></g>`;
const floret = (x, y, r, k, c) =>
  `<g transform="translate(${N2(x)} ${N2(y)}) rotate(${N2(r)}) scale(${N2(k * 100) / 100})"><path d="M0,0 C-26,-6 -26,-34 0,-36 C26,-34 26,-6 0,0 Z M0,0 C6,-26 34,-26 36,0 C34,26 6,26 0,0 Z M0,0 C26,6 26,34 0,36 C-26,34 -26,6 0,0 Z M0,0 C-6,26 -34,26 -36,0 C-34,-26 -6,-26 0,0 Z" fill="${c}"/><circle r="5" fill="#fff"/></g>`;
const ajisai = (cs, sd) =>
  `<path d="M-40,40 C-130,20 -150,70 -170,120 C-110,130 -50,110 -20,60 Z M40,40 C130,20 150,70 170,120 C110,130 50,110 20,60 Z" fill="#bfe6cb"/><circle r="92" fill="${cs[0]}"/>` +
  [
    [0, 0],
    ...[0, 60, 120, 180, 240, 300].map((a) => [a + 12, 46]),
    ...Array.from({ length: 11 }, (_, k) => [(k * 360) / 11, 88]),
  ]
    .map(([a, l], k) =>
      floret(
        Math.cos((a * Math.PI) / 180) * l,
        Math.sin((a * Math.PI) / 180) * l,
        40 * seed("aj" + sd, k),
        0.82,
        cs[1 + (k % (cs.length - 1))],
      ),
    )
    .join("");
const tartan = (id, b, d, l, t) =>
  `<pattern id="${id}" width="112" height="112" patternUnits="userSpaceOnUse"><rect width="112" height="112" fill="${b}"/><g fill="${d}" fill-opacity=".42"><rect x="14" width="40" height="112"/><rect y="14" width="112" height="40"/></g><g fill="${d}" fill-opacity=".42"><rect x="66" width="8" height="112"/><rect y="66" width="112" height="8"/></g><g fill="${l}" fill-opacity=".85"><rect x="32" width="4" height="112"/><rect y="32" width="112" height="4"/></g><g fill="${t}" fill-opacity=".8"><rect x="92" width="4" height="112"/><rect y="92" width="112" height="4"/></g></pattern>`;
const pleat = (x, y, w, h, r, id, sh) =>
  `<g transform="translate(${N2(x)} ${N2(y)}) rotate(${r})"><rect x="${-w / 2}" y="${-h / 2}" width="${w}" height="${h}" rx="10" fill="url(#${id})"/>${Array.from({ length: Math.floor(w / 84) }, (_, k) => `<rect x="${N2(-w / 2 + 84 * (k + 1) - 12)}" y="${-h / 2}" width="12" height="${h}" fill="${sh}" fill-opacity=".16"/>`).join("")}</g>`;
// hitode grey: a black cat. y = 0 is the edge it looks over, everything below is hidden by the cover
const paw = (c) =>
  `<g fill="${c}"><path d="M0,-4 C16,-4 30,12 28,24 C26,36 12,32 0,32 C-12,32 -26,36 -28,24 C-30,12 -16,-4 0,-4 Z"/><ellipse cx="-30" cy="-6" rx="9" ry="13" transform="rotate(-24 -30 -6)"/><ellipse cx="-12" cy="-24" rx="9.5" ry="14" transform="rotate(-7 -12 -24)"/><ellipse cx="12" cy="-24" rx="9.5" ry="14" transform="rotate(7 12 -24)"/><ellipse cx="30" cy="-6" rx="9" ry="13" transform="rotate(24 30 -6)"/></g>`;
const yarn = `<circle r="44" fill="#ef8f9a"/><g fill="none" stroke="#fbd0d4" stroke-width="5" stroke-linecap="round"><path d="M-36,-14 C-14,-34 16,-34 35,-16 M-41,4 C-18,-18 18,-20 42,2 M-36,22 C-16,0 14,-4 37,20"/><path d="M-8,40 C-20,26 -18,10 -6,2 M12,40 C2,28 4,12 18,4"/></g>`;
// plain silhouettes: no face, the outline has to do it
const FUR = "#36363d",
  CATP = {
    peek: [
      "-60 -70 120 130",
      '<g fill="#36363d"><path d="M-40,52 C-52,26 -53,-4 -44,-22 C-44,-36 -42,-50 -38,-61 Q-36,-66 -32,-62 C-25,-56 -18,-49 -13,-42 C-5,-45 5,-45 13,-42 C18,-49 25,-56 32,-62 Q36,-66 38,-61 C42,-50 44,-36 44,-22 C53,-4 52,26 40,52 Z"/></g>',
    ],
    nap: [
      "-100 -90 200 140",
      '<g fill="#36363d"><path d="M60,-6 C82,-2 98,-14 92,-32 C88,-43 75,-42 75,-32" fill="none" stroke="#36363d" stroke-width="11" stroke-linecap="round"/><path d="M-58,30 C-60,-14 -38,-46 6,-50 C50,-53 80,-26 77,30 Z"/><path transform="translate(-53 -8) rotate(-4)" d="M-26,2 C-29,-7 -27,-15 -23,-20 C-24,-28 -23,-35 -21,-41 Q-19.5,-44.5 -17,-42 C-13,-38 -10,-35 -7,-31 C-3,-32.500 3,-32.500 7,-31 C10,-35 13,-38 17,-42 Q19.5,-44.5 21,-41 C23,-35 24,-28 23,-20 C27,-15 29,-7 26,2 C20,17 -20,17 -26,2 Z"/></g>',
    ],
    walk: [
      "-100 -100 200 140",
      '<g fill="#36363d"><path d="M50,-42 C70,-42 70,-58 72,-70 C74,-82 84,-86 90,-79" fill="none" stroke="#36363d" stroke-width="9" stroke-linecap="round"/><path d="M-50,-56 C-34,-50 -12,-47 8,-50 C30,-55 52,-54 57,-38 C60,-28 57,-22 60,-13 C62,-8 63,-4 62,4 L51,4 C50,-6 44,-12 40,-20 C37,-12 33,-6 33,4 L22,4 C21,-8 24,-15 23,-22 C8,-17 -8,-17 -20,-20 C-20,-12 -17,-6 -17,4 L-28,4 C-30,-5 -32,-11 -33,-18 C-38,-11 -44,-5 -46,4 L-57,4 C-56,-8 -50,-18 -50,-28 Z"/><path transform="translate(-58 -46) rotate(-5)" d="M-26,2 C-29,-7 -27,-15 -23,-20 C-24,-28 -23,-35 -21,-41 Q-19.5,-44.5 -17,-42 C-13,-38 -10,-35 -7,-31 C-3,-32.500 3,-32.500 7,-31 C10,-35 13,-38 17,-42 Q19.5,-44.5 21,-41 C23,-35 24,-28 23,-20 C27,-15 29,-7 26,2 C20,17 -20,17 -26,2 Z"/></g>',
    ],
    stretch: [
      "-110 -100 210 140",
      '<g fill="#36363d"><path d="M58,-58 C76,-62 70,-82 82,-88 C90,-92 97,-84 92,-77" fill="none" stroke="#36363d" stroke-width="9" stroke-linecap="round"/><path d="M-90,4 C-96,4 -96,-7 -90,-8 C-76,-9 -66,-12 -56,-20 C-30,-28 -14,-34 4,-50 C22,-67 52,-72 63,-54 C70,-42 64,-30 66,-18 C67,-10 69,-4 68,4 L55,4 C54,-8 50,-14 45,-22 C43,-12 41,-4 41,4 L29,4 C28,-8 30,-18 28,-28 C14,-20 0,-10 -20,-5 C-34,-1 -46,4 -60,4 Z"/><path transform="translate(-58 -22) rotate(-6)" d="M-26,2 C-29,-7 -27,-15 -23,-20 C-24,-28 -23,-35 -21,-41 Q-19.5,-44.5 -17,-42 C-13,-38 -10,-35 -7,-31 C-3,-32.500 3,-32.500 7,-31 C10,-35 13,-38 17,-42 Q19.5,-44.5 21,-41 C23,-35 24,-28 23,-20 C27,-15 29,-7 26,2 C20,17 -20,17 -26,2 Z"/></g>',
    ],
    sit: [
      "-60 -120 130 160",
      '<g fill="#36363d"><path d="M20,2 C44,6 62,-6 56,-24 C52,-36 40,-34 41,-25" fill="none" stroke="#36363d" stroke-width="10" stroke-linecap="round"/><path d="M-31,22 C-39,-8 -33,-34 -18,-50 L-16,-62 L16,-62 L18,-50 C33,-34 39,-8 31,22 Z"/><path transform="translate(0 -66)" d="M-26,2 C-29,-7 -27,-15 -23,-20 C-24,-28 -23,-35 -21,-41 Q-19.5,-44.5 -17,-42 C-13,-38 -10,-35 -7,-31 C-3,-32.500 3,-32.500 7,-31 C10,-35 13,-38 17,-42 Q19.5,-44.5 21,-41 C23,-35 24,-28 23,-20 C27,-15 29,-7 26,2 C20,17 -20,17 -26,2 Z"/></g>',
    ],
    tail: [
      "-40 -40 80 100",
      '<g fill="#36363d"><path d="M0,-30 C-2,8 -12,26 2,40 C14,50 32,42 28,28" fill="none" stroke="#36363d" stroke-width="12" stroke-linecap="round"/></g>',
    ],
  };
const uri = (b, i) =>
  `url("data:image/svg+xml,${encodeURIComponent(`<svg xmlns="http://www.w3.org/2000/svg" viewBox="${b}">${i}</svg>`).replace(/[()']/g, (m) => "%" + m.charCodeAt(0).toString(16))}")`;
const CATS = { ...CATP, ball: ["-50 -90 100 100", `<g transform="translate(0 -32) scale(.74)">${yarn}</g>`] },
  CK = { peek: 1, nap: 1, walk: 0.86, stretch: 0.86, sit: 0.84, tail: 1, ball: 1 };
const MOONCAT = "#efecf5";
const scenes = {
  pink: ["spring", "nspring"],
  sky: ["summer", "nsky"],
  teal: ["sea", "nsea"],
  green: ["clover", "nfire"],
  amber: ["wood", "nlamp"],
  violet: ["ajisai", "nrain"],
  blue: ["winter", "nsnow"],
  graphite: ["cat", "ncat"],
};
const SKY = {
  spring: ["#ffe3ec", "#fff4f7"],
  nspring: ["#191c3d", "#33305f"],
  summer: ["#a9defa", "#e3f6ff"],
  nsky: ["#0f1a42", "#2a4684"],
  sea: ["#c3f0ea", "#a3e1d9"],
  nsea: ["#0a222e", "#124150"],
  clover: ["#d2efd6", "#f0faf0"],
  nfire: ["#0e211c", "#1a392b"],
  wood: ["#ffe6c4", "#fff5e4"],
  nlamp: ["#181a30", "#42303a"],
  ajisai: ["#e1dafb", "#f4f1fe"],
  nrain: ["#171634", "#2a2857"],
  winter: ["#cfe0f7", "#eef4fd"],
  nsnow: ["#0f1936", "#263f72"],
  cat: ["#e7e7eb", "#e7e7eb"],
  ncat: ["#222228", "#2b2b33"],
};
const FRAMES = {
  spring: "#ffffff",
  nspring: "#d8cbdc",
  summer: "#ffffff",
  nsky: "#bccbe8",
  sea: "#ffffff",
  nsea: "#bcd6d6",
  clover: "#ffffff",
  nfire: "#c3d6c8",
  wood: "#ffffff",
  nlamp: "#dccab5",
  ajisai: "#ffffff",
  nrain: "#cbc2e8",
  winter: "#ffffff",
  nsnow: "#bfcbe7",
  cat: "#ffffff",
  ncat: "#cfccd8",
};
const wrapSvg = (W, HH, df, o, raw) => {
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" preserveAspectRatio="none" width="${W}" height="${N2(HH)}" viewBox="0 0 ${W} ${N2(HH)}"><defs>${df}</defs>${o}</svg>`;
  return raw ? svg : `url("data:image/svg+xml,${encodeURIComponent(svg).replace(/[()']/g, (m) => "%" + m.charCodeAt(0).toString(16))}")`;
};
const wrapAt = (tiled, HH, y, margin, fn) => {
  if (!tiled) return fn(y);
  const y0 = ((y % HH) + HH) % HH;
  let out = fn(y0);
  if (y0 < margin) out += fn(y0 + HH);
  if (y0 > HH - margin) out += fn(y0 - HH);
  return out;
};

export function illustrations(PH) {
  const cache = new Map();
  const MAX_CACHE = 160;
  const once = (key, build) => {
    if (cache.has(key)) {
      const value = cache.get(key);
      cache.delete(key);
      cache.set(key, value);
      return value;
    }
    const value = build();
    if (cache.size >= MAX_CACHE) cache.delete(cache.keys().next().value);
    cache.set(key, value);
    return value;
  };
  // where is there room? walk up from every cover's top edge until something is in the way
  const catSpots = (list, pos, BD, dk) => {
    const S = PH ? 0.6 : 0.92,
      pad = PH ? 0 : 27,
      box = list.map((v) => {
        const p = pos[v.id],
          w = p.w + BD * 2,
          h = p.h + BD * 2,
          a = (p.tilt * Math.PI) / 180;
        return {
          p,
          w,
          h,
          c: Math.cos(a),
          s: Math.sin(a),
          x: p.x + w / 2,
          y: p.y + h / 2,
          maxR: Math.hypot(w / 2, h / 2 + pad),
        };
      });
    const hit = (X, Y, me) =>
      box.some((b) => {
        if (b === me) return false;
        const dx = X - b.x,
          dy = Y - b.y;
        if (Math.abs(dx) >= b.maxR || Math.abs(dy) >= b.maxR) return false;
        const u = dx * b.c + dy * b.s,
          v = -dx * b.s + dy * b.c;
        return Math.abs(u) < b.w / 2 && v > -b.h / 2 && v < b.h / 2 + pad;
      });
    const at = (b, u, v) => [b.x + u * b.c - v * b.s, b.y + u * b.s + v * b.c];
    const free = (b, u, hw, dir, max) => {
      for (let t = 4; t <= max; t += 4)
        for (const e of [-1, -0.5, 0, 0.5, 1]) {
          const [X, Y] = at(b, u + e * hw, dir * (b.h / 2 + t));
          if (Y < (PH ? -2 : -38) || hit(X, Y, b)) return t - 4;
        }
      return max;
    };
    const c = [];
    for (const b of box)
      for (const k of [-0.26, -0.18, -0.1, 0, 0.1, 0.18, 0.26]) {
        const u = k * b.w,
          room = b.w / 2 - Math.abs(u),
          can = [];
        if (room > 60 * S) {
          const f = free(b, u, 42 * S, -1, 92 * S);
          if (f >= 88 * S) can.push("sit");
          if (f >= 40 * S) can.push("peek");
          if (room > 78 * S) {
            const g = free(b, u, 88 * S, -1, 82 * S);
            if (g >= 60 * S) can.unshift("nap");
            if (g >= 78 * S) can.unshift("walk", "stretch");
          }
          if (can.length)
            c.push({
              b,
              u,
              can,
              f: Math.min(f, 66 * S),
              v: can.length > 1 ? 1.5 + can.length * 0.1 : Math.min(f, 66 * S) / (66 * S),
            });
        }
      }
    c.sort((m, n) => n.v - m.v || m.b.y - n.b.y || Math.abs(m.u) - Math.abs(n.u));
    const out = [],
      D = PH ? 225 : 500,
      used = {};
    for (const k of c) {
      const [X, Y] = at(k.b, k.u, -k.b.h / 2);
      if (out.some((q) => Math.hypot(q.X - X, (q.Y - Y) * 1.25) < D)) continue;
      out.push({ ...k, X, Y });
    }
    out.sort((m, n) => m.Y - n.Y);
    for (const q of out) {
      q.kind = [...q.can].sort((m, n) => (used[m] || 0) - (used[n] || 0))[0];
      used[q.kind] = (used[q.kind] || 0) + 1;
    }
    const r = [];
    for (const { b, u, kind, f, X, Y } of out) {
      const sink = kind === "peek" ? Math.max(0, 64 * S - f) : 0;
      r.push([kind, X, Y + (kind === "peek" ? -2 * S : 0) + sink, b.p.tilt]);
      if (kind === "nap")
        for (const e of [1, -1]) {
          const g = u + e * 124 * S;
          if (Math.abs(g) + 34 * S < b.w / 2 && free(b, g, 24 * S, -1, 62 * S) >= 56 * S) {
            const [tx, ty] = at(b, g, -b.h / 2);
            r.push(["ball", tx, ty, b.p.tilt]);
            break;
          }
        }
      if (kind === "peek")
        for (const g of seedless(b, u)) {
          const ft = free(b, g, 24 * S, 1, 52 * S);
          if (ft >= 44 * S) {
            const [tx, ty] = at(b, g, b.h / 2);
            r.push(["tail", tx, ty, b.p.tilt]);
            break;
          }
        }
    }
    return r.map(([k, X, Y, t]) => {
      const [x0, y0, w, h] = CATS[k][0].split(" ").map((v) => v * CK[k]);
      return {
        s: `position:absolute;z-index:0;pointer-events:none;left:0;top:0;translate:${N2(X + x0 * S)}px ${N2(Y + y0 * S)}px;width:${N2(w * S)}px;height:${N2(h * S)}px;transform-origin:${(-x0 / w) * 100}% ${(-y0 / h) * 100}%;transform:rotate(${N2(t)}deg);background:${once("cat" + k + (dk ? "!" : ""), () => uri(CATS[k][0], dk ? CATS[k][1].replaceAll(FUR, MOONCAT).replace("#ef8f9a", "#b9606e").replace("#fbd0d4", "#e3a3ab") : CATS[k][1]))} 0 0/100% 100%`,
      };
    });
  };
  const seedless = (b, u) => [
    u > 0 ? -b.w * 0.3 : b.w * 0.3,
    -b.w * 0.12,
    b.w * 0.12,
    u > 0 ? b.w * 0.3 : -b.w * 0.3,
  ];
  // ---- the same places after dark ----
  const rg = (id, c, a) =>
      `<radialGradient id="${id}"><stop offset="0" stop-color="${c}" stop-opacity="${a}"/><stop offset="1" stop-color="${c}" stop-opacity="0"/></radialGradient>`,
    orb = (x, y, r, id) => `<circle cx="${N2(x)}" cy="${N2(y)}" r="${N2(r)}" fill="url(#${id})"/>`;
  const litSakura = `${[0, 72, 144, 216, 288].map((a) => `<path d="${PET}" fill="url(#pl)" transform="rotate(${a})"/>`).join("")}<circle r="8" fill="#d75c92"/>${[0, 72, 144, 216, 288].map((a) => `<circle r="3.4" cy="-25" fill="#d75c92" transform="rotate(${a})"/>`).join("")}`;
  const twink = (c) =>
    `<path d="M0,-30 C2,-7 7,-2 30,0 C7,2 2,7 0,30 C-2,7 -7,2 -30,0 C-7,-2 -2,-7 0,-30 Z" fill="${c}"/>`;
  const burst = (a, b, n) =>
    Array.from({ length: n }, (_, k) => {
      const t = (k * 360) / n,
        o = k % 2;
      return `<g transform="rotate(${N2(t)})"><path d="M-1.2,-30 L0,${o ? -70 : -86} L1.2,-30 Z" fill="${a}" stroke="${a}" stroke-width="2.4" stroke-linejoin="round"/><circle cy="${o ? -80 : -97}" r="${o ? 2.6 : 3.4}" fill="${b}"/></g>`;
    }).join("") +
    Array.from(
      { length: n / 2 },
      (_, k) =>
        `<g transform="rotate(${N2(((k + 0.5) * 720) / n)})"><path d="M0,-12 V-25" stroke="${b}" stroke-width="3" stroke-linecap="round"/><circle cy="-48" r="2.2" fill="${b}"/></g>`,
    ).join("");
  const crescent = `<path d="M18,-44 A48,48 0 1 0 46,18 A38,38 0 1 1 18,-44 Z" fill="#f8e9b8" stroke="#f8e9b8" stroke-width="4" stroke-linejoin="round"/>`;
  // a jellyfish, drawn around its bell
  const jelly = `<g fill="none" stroke="url(#jt)" stroke-linecap="round"><path d="M-40,12 C-56,48 -26,74 -44,122 M40,12 C56,52 24,80 40,128" stroke-width="5"/><path d="M-22,16 C-32,58 -6,84 -18,142 M22,16 C32,52 8,88 20,136" stroke-width="7"/><path d="M0,16 C-12,56 14,84 0,158" stroke-width="9"/></g><path d="M-64,14 C-70,-38 -38,-72 0,-72 C38,-72 70,-38 64,14 C56,24 44,24 36,15 C28,25 10,25 0,15 C-10,25 -28,25 -36,15 C-44,24 -56,24 -64,14 Z" fill="url(#jb)"/><path d="M-44,-8 C-44,-36 -26,-53 -4,-56" fill="none" stroke="#fff" stroke-opacity=".75" stroke-width="6" stroke-linecap="round"/><g fill="#eafffb" fill-opacity=".5"><ellipse cx="-14" cy="-20" rx="11" ry="14"/><ellipse cx="15" cy="-20" rx="11" ry="14"/></g>`;
  const jellyDefs = `<linearGradient id="jb" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#b6fff0" stop-opacity=".95"/><stop offset="1" stop-color="#4fb9bd" stop-opacity=".42"/></linearGradient><linearGradient id="jt" gradientUnits="userSpaceOnUse" x1="0" y1="10" x2="0" y2="150"><stop offset="0" stop-color="#9af0e4" stop-opacity=".75"/><stop offset="1" stop-color="#9af0e4" stop-opacity="0"/></linearGradient>`;
  const bulb = `<rect x="-6" y="-2" width="12" height="11" rx="3" fill="#6b4a34"/><path d="M-6,8 C-18,16 -17,38 0,40 C17,38 18,16 6,8 Z" fill="#ffe09a"/><path d="M-7,18 C-9,23 -8,28 -5,31" fill="none" stroke="#fffbe9" stroke-width="3.4" stroke-linecap="round"/>`;
  // a small house: y = 0 is the ground, hidden by the covers in front
  const house = (w, h, c, lit) =>
    `<path d="M${-w / 2},40 V${-h} H${w / 2} V40 Z" fill="${c}"/><path d="M${-w / 2 - 12},${-h + 5} L0,${-h - w * 0.52} L${w / 2 + 12},${-h + 5} Q${w / 2 + 14},${-h + 12} ${w / 2 + 5},${-h + 12} H${-w / 2 - 5} Q${-w / 2 - 14},${-h + 12} ${-w / 2 - 12},${-h + 5} Z" fill="#dfe9fb"/>` +
    lit
      .map(
        ([x, y]) =>
          `<g transform="translate(${x} ${-h + y})"><rect x="-12" y="-13" width="24" height="26" rx="4" fill="#ffd98c"/><path d="M0,-13 V13 M-12,0 H12" stroke="${c}" stroke-width="2.6"/><path d="M-15,15 H15" stroke="#dfe9fb" stroke-width="5" stroke-linecap="round"/></g>`,
      )
      .join("");
  const snowLamp = (x, y, z, len) =>
    orb(x, y, 330 * z, "wg") +
    G(
      x,
      y,
      0,
      z,
      `<rect x="-5" y="34" width="10" height="${len}" fill="#0f1830"/><path d="M-16,34 H16 L10,46 H-10 Z" fill="#0f1830"/><path d="M-30,-34 H30 L19,34 H-19 Z" fill="url(#gl)"/><path d="M0,-34 V34 M-30,-34 L-19,34 M30,-34 L19,34" stroke="#0f1830" stroke-width="4" fill="none"/><path d="M-40,-34 L-13,-58 H13 L40,-34 Z" fill="#0f1830"/><path d="M-43,-34 C-40,-46 -24,-52 -15,-64 C-8,-72 9,-72 15,-64 C24,-52 40,-46 43,-34 C36,-29 30,-38 22,-36 C14,-34 10,-40 2,-38 C-8,-35 -12,-40 -22,-37 C-30,-35 -36,-29 -43,-34 Z" fill="#f4f8ff"/>`,
    );
  const snowGround = (raw = false) => {
    const W = PH ? 390 : 1280,
      GH = PH ? 380 : 740,
      T = PH ? 0.62 : 1,
      gy = GH - (PH ? 108 : 134),
      df =
        rg("wg", "#ffcf86", 0.6) +
        `<linearGradient id="gl" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#fff3cf"/><stop offset="1" stop-color="#ffc869"/></linearGradient>`,
      hill = (dy, c, f) =>
        `<path d="M0,${N2(gy + dy * T)} C${N2(W * 0.25)},${N2(gy + (dy + 26 * f) * T)} ${N2(W * 0.45)},${N2(gy + (dy - 34 * f) * T)} ${N2(W * 0.7)},${N2(gy + (dy - 10 * f) * T)} S${N2(W * 0.92)},${N2(gy + (dy + 18 * f) * T)} ${W},${N2(gy + (dy - 10 * f) * T)} V${GH} H0 Z" fill="${c}"/>`,
      o =
        hill(-18, "#35508a", 1) +
        snowLamp(W * (PH ? 0.84 : 0.86), gy - (PH ? 92 : 236), PH ? 0.5 : 1.06, PH ? 190 : 260) +
        hill(12, "#5f7dbb", -1);
    return { svg: wrapSvg(W, GH, df, o, raw), ratio: W / GH };
  };
  const night = (kind, W, HH, raw, tiled = false) => {
    const S = PH ? 0.62 : 1,
      R = (a, b) => seed("nt" + kind + a, b),
      big = W === 1280 || W === 390,
      n = big ? Math.max(2, Math.round(HH / (PH ? 300 : 400) / 2) * 2) : 1,
      st = HH / n,
      T = big ? S : W / 520,
      put = (y, margin, fn) => wrapAt(tiled, HH, y, margin, fn);
    let o = "",
      df = "";
    if (!tiled) {
      const bg = SKY[kind];
      df = `<linearGradient id="sk" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="${bg[0]}"/><stop offset="1" stop-color="${bg[1]}"/></linearGradient>`;
      o = `<rect width="${W}" height="${HH}" fill="url(#sk)"/>`;
    }
    if (kind === "nspring") {
      df += rg("g1", "#ff9ec6", 0.3); // lit branches reaching in from the edge: dark flowers behind, pale ones in front
      const bough = (x, y, z, dir, sd) => {
        let q = orb(0, 0, 250, "g1"),
          w = `<path d="M${-230 * dir},40 C${-130 * dir},34 ${-60 * dir},10 ${150 * dir},-34 M${-90 * dir},26 C${-50 * dir},50 ${0},70 ${70 * dir},74" fill="none" stroke="#4b3550" stroke-width="11" stroke-linecap="round"/>`;
        const C = [
          ["#8d5a8c", "#a86d9f"],
          ["#cf86b2", "#b25f93"],
          ["#f3b7d2", "#d9709f"],
          ["#ffe3ee", "#e58bb2"],
        ];
        for (let l = 0; l < 4; l++)
          for (let k = 0; k < [13, 12, 10, 6][l]; k++) {
            const r = (b) => R(sd * 100 + l * 20 + k, b),
              t = r(1),
              px = (-200 + t * 350) * dir,
              py = 34 - t * 62 + (r(2) - 0.5) * [150, 120, 92, 64][l];
            w += G(px, py, r(3) * 72, [0.5, 0.46, 0.42, 0.38][l] + r(4) * 0.1, sakura(C[l][0], C[l][1]));
          }
        return `<g transform="translate(${N2(x)} ${N2(y)}) scale(${N2(z)})">${q}${w}</g>`;
      };
      const at =
        W === 1280
          ? [
              [90, 452, 0.92, 1],
              [1196, 96, 0.8, -1],
            ]
          : W === 390
            ? [
                [330, 182, 0.5, -1],
                [40, 344, 0.5, 1],
              ]
            : [[W * 0.28, HH * 0.56, T * 1.15, 1]];
      if (big)
        for (let k = 1; k < n; k++)
          at.push(k % 2 ? [W * 0.95, st * (k + 0.75), 1 * S, -1] : [W * 0.05, st * (k + 0.75), 1 * S, 1]);
      at.forEach(([x, y, z, d], i) => {
        o += put(y, 270 * z, (yy) => bough(x, yy, z, d, i + 1));
      });
      for (let k = 0; k < (big ? n * 8 : 6); k++) {
        const z = (0.2 + R(k, 4) * 0.16) * T,
          petal = `<path d="${PET}" fill="${k % 3 ? "#e9a6c6" : "#ffe0ec"}"/>`;
        o += put(HH * R(k, 2), 90 * z, (yy) => G(W * R(k, 1), yy, R(k, 3) * 360, z, petal));
      }
    }
    if (kind === "nsky") {
      df += rg("mw", "#8fa8ff", 0.2) + rg("mv", "#c9a6f5", 0.14); // the milky way: soft clouds strung along a slant, no edges
      for (let j = 0; j < (big ? Math.ceil(n / 2) : 1); j++)
        for (let k = 0; k < 9; k++) {
          const t = k / 8,
            x = W * (-0.08 + t * 1.16),
            y = big ? st * (j * 2 + (j % 2 ? 0.1 + t * 1.25 : 1.3 - t * 1.25)) : HH * (1 - t),
            q = 0.8 + R(k + j * 9, 11) * 0.5,
            cloudOrb = orb(0, (R(k + j * 9, 12) - 0.5) * 60 * T, 170 * T, k % 3 ? "mw" : "mv");
          o += put(
            y,
            260 * q * T,
            (yy) =>
              `<g transform="translate(${N2(x)} ${N2(yy)}) rotate(${j % 2 ? 34 : -34}) scale(${N2(1.9 * q)} ${N2(q * 0.95)})">${cloudOrb}</g>`,
          );
        }
      for (let k = 0; k < (big ? n * (PH ? 46 : 110) : 46); k++) {
        const z = R(k, 3),
          rad = (0.9 + z * z * 2.5) * (PH ? 0.8 : 1),
          fill = z > 0.8 ? "#fff" : k % 4 ? "#b8c9f7" : "#ffe3ae";
        o += put(HH * R(k, 2), rad + 2, (yy) => `<circle cx="${N2(W * R(k, 1))}" cy="${N2(yy)}" r="${N2(rad)}" fill="${fill}"/>`);
      }
      for (let k = 0; k < (big ? n * 4 : 4); k++) {
        const z = (0.28 + R(k, 8) * 0.42) * T,
          star = twink(k % 3 ? "#e8eeff" : "#ffe2a3");
        o += put(HH * R(k, 7), 34 * z, (yy) => G(W * R(k, 6), yy, 0, z, star));
      }
      const con = (x, y, z, r, p) =>
        put(
          y,
          175 * z,
          (yy) =>
            G(
              x,
              yy,
              r,
              z,
              `<path d="M${p.map((q) => q.join(",")).join(" L")}" fill="none" stroke="#9db4f2" stroke-width="2.2"/>` +
                p.map(([a, b], i) => `<circle cx="${a}" cy="${b}" r="${i % 3 ? 5 : 7.5}" fill="#fff"/>`).join(""),
            ),
        );
      const dip = [
          [-160, -28],
          [-100, -34],
          [-48, -14],
          [8, -2],
          [22, 38],
          [112, 44],
          [128, -8],
          [8, -2],
        ],
        cyg = [
          [-120, 34],
          [-52, 6],
          [0, -8],
          [62, -24],
          [130, -22],
        ];
      const shot = (x, y, z) =>
        put(
          y,
          95 * z,
          (yy) =>
            `<g transform="translate(${N2(x)} ${N2(yy)}) rotate(-24) scale(${z})"><path d="M0,-3.4 A3.4,3.4 0 0 0 0,3.4 L190,0 Z" fill="url(#sh)"/></g>`,
        );
      df += `<linearGradient id="sh"><stop offset="0" stop-color="#fff"/><stop offset="1" stop-color="#cfdcff" stop-opacity="0"/></linearGradient>`;
      if (W === 1280)
        o += con(566, 438, 0.56, 0, dip) + con(944, 454, 0.46, 0, cyg) + shot(440, 160, 1) + shot(60, 470, 0.62);
      else if (W === 390) o += shot(112, 92, 0.3) + con(204, 346, 0.42, 0, cyg) + con(330, 178, 0.3, 10, dip);
      else o += con(W * 0.42, HH * 0.55, T * 1.15, -8, dip) + shot(W * 0.6, HH * 0.34, T);
      if (big)
        for (let k = 2; k < n; k++)
          o += con(W * (k % 2 ? 0.3 : 0.7), st * (k + 0.5), 1.1 * S, k * 20, k % 2 ? cyg : dip);
    }
    if (kind === "nrain") {
      // the hydrangeas again, wet and dim, with the rain catching the light
      df +=
        rg("hy", "#a78bff", 0.2) +
        `<radialGradient id="hs" gradientUnits="userSpaceOnUse" cx="-34" cy="-52" r="176"><stop offset=".2" stop-color="#1c1a3e" stop-opacity="0"/><stop offset="1" stop-color="#1c1a3e" stop-opacity=".86"/></radialGradient>`;
      const C = [
          ["#4a3f8c", "#7467bd", "#8b7dd2", "#6256a6"],
          ["#3a4d8a", "#5a75bb", "#7089cf", "#4a63a6"],
          ["#5c4384", "#8a68b6", "#a07dca", "#75569e"],
        ],
        leafy = (w) =>
          w.replace("#bfe6cb", "#213f52").replaceAll('r="5" fill="#fff"', 'r="4" fill="#d9d2ff"') +
          '<circle r="134" fill="url(#hs)"/>';
      const L =
        W === 1280
          ? [
              [540, 74, 1.12, 0],
              [-8, 452, 1.3, 1],
              [1276, 420, 1.34, 2],
            ]
          : W === 390
            ? [
                [356, 176, 0.66, 0],
                [2, 344, 0.66, 1],
              ]
            : [
                [W * 0.22, HH * 0.66, T * 1.6, 0],
                [W * 0.84, HH * 0.4, T * 1.3, 1],
              ];
      if (big) for (let k = 1; k < n; k++) L.push([W * (k % 2 ? 0.97 : 0.03), st * (k + 0.95), 1.4 * S, k % 3]);
      for (const [x, y, z, i] of L) {
        const bush = leafy(ajisai(C[i], "n" + i));
        o += put(y, z * 240, (yy) => orb(x, yy, z * 230, "hy") + G(x, yy, (i - 1) * 14, z, bush));
      }
      for (let k = 0; k < (big ? n * (PH ? 24 : 54) : 16); k++) {
        const l = (22 + R(k, 3) * 34) * (PH ? 0.7 : 1),
          x = W * R(k, 1),
          y = HH * R(k, 2),
          op = N2(0.25 + R(k, 4) * 0.45);
        o += put(
          y,
          l + 4,
          (yy) =>
            `<path d="M${N2(x)},${N2(yy)} l${N2(-l * 0.16)},${N2(l)}" stroke="#cfd6ff" stroke-opacity="${op}" stroke-width="${PH ? 1.4 : 2}" stroke-linecap="round"/>`,
        );
      }
    }
    if (kind === "nsea") {
      df += jellyDefs + rg("jg", "#5fe3d6", 0.3);
      for (let k = 0; k < (big ? n * 2 : 2); k++) {
        const y = big ? st * (k / 2 + 0.28) : HH * (0.3 + k * 0.42),
          a = 13 * T,
          l = 150 * T;
        o += put(y, a * 2 + 6, (yy) => {
          let d = `M${-l},${N2(yy)}`;
          for (let x = -l; x < W + l; x += l) d += ` q${l / 4},${-a} ${l / 2},0 t${l / 2},0`;
          return `<path d="${d}" fill="none" stroke="#7fd8d4" stroke-opacity="${k % 2 ? 0.16 : 0.26}" stroke-width="${N2(3.4 * T)}"/>`;
        });
      }
      for (let k = 0; k < (big ? n * 16 : 10); k++) {
        const rad = (1.3 + R(k, 3) * 2.6) * (PH ? 0.8 : 1),
          op = N2(0.3 + R(k, 4) * 0.5);
        o += put(
          HH * R(k, 2),
          rad + 2,
          (yy) => `<circle cx="${N2(W * R(k, 1))}" cy="${N2(yy)}" r="${N2(rad)}" fill="#a9fff1" fill-opacity="${op}"/>`,
        );
      }
      const L =
        W === 1280
          ? [
              [548, 128, 0.72, 14],
              [22, 424, 1.1, -12],
              [1252, 352, 1.3, 10],
              [604, 436, 0.34, -22],
            ]
          : W === 390
            ? [
                [128, 66, 0.25, 14],
                [352, 178, 0.44, 12],
                [14, 336, 0.5, -12],
                [214, 540, 0.4, 10],
              ]
            : [
                [W * 0.32, HH * 0.44, T * 1.35, -14],
                [W * 0.78, HH * 0.5, T * 0.74, 16],
              ];
      if (big)
        for (let k = 2; k < n; k++) L.push([W * (k % 2 ? 0.05 : 0.95), st * (k + 0.8), 1.25 * S, k % 2 ? -14 : 12]);
      for (const [x, y, z, r] of L)
        o += put(y, z * 210, (yy) => orb(x, yy, z * 200, "jg") + G(x, yy, r, z, jelly));
    }
    if (kind === "nfire") {
      df += rg("fg", "#dcff7a", 0.55);
      const A = ["#1d4433", "#28553f", "#17372b"],
        leaf = (x, y, r, z, i) => put(y, 85 * z, (yy) => G(x, yy, r, z, clover(A[i % 3], "#34684d", i % 2)));
      const L =
        W === 1280
          ? [
              [10, 470, 34, 1.7, 0],
              [120, 420, -18, 0.95, 1],
              [1270, 110, 200, 1.6, 1],
              [1250, 470, -30, 1.35, 0],
              [560, 60, 160, 0.9, 2],
            ]
          : W === 390
            ? [
                [4, 344, 30, 0.9, 0],
                [388, 176, 200, 0.9, 1],
                [384, 540, -30, 0.8, 0],
              ]
            : [
                [W * 0.12, HH * 0.78, 24, T * 1.9, 0],
                [W * 0.94, HH * 0.9, -30, T * 1.5, 1],
              ];
      if (big)
        for (let k = 2; k < n; k++)
          L.push(
            [W * (k % 2 ? 0.97 : 0.03), st * (k + 0.75), k % 2 ? -30 : 30, 1.8 * S, k],
            [W * (k % 2 ? 0.88 : 0.12), st * (k + 0.98), k * 40, 1 * S, k + 1],
          );
      for (const q of L) o += leaf(...q);
      const F =
        W === 1280
          ? [
              [604, 436, 1],
              [520, 118, 0.8],
              [690, 470, 0.5],
              [912, 448, 0.9],
              [420, 452, 0.55],
              [24, 250, 0.7],
              [1256, 300, 0.8],
              [600, 150, 0.45],
            ]
          : W === 390
            ? [
                [128, 76, 0.62],
                [206, 350, 0.6],
                [268, 176, 0.45],
                [380, 340, 0.55],
                [10, 250, 0.4],
                [196, 534, 0.6],
              ]
            : [
                [W * 0.4, HH * 0.4, T * 1.3],
                [W * 0.66, HH * 0.6, T * 0.9],
                [W * 0.78, HH * 0.26, T * 0.7],
                [W * 0.22, HH * 0.28, T * 0.6],
                [W * 0.52, HH * 0.8, T * 0.6],
              ];
      if (big)
        for (let k = 0; k < (n - 1) * 6; k++)
          F.push([W * R(k, 1), st * 1.3 + (HH - st * 1.3) * R(k, 2), (0.4 + R(k, 3) * 0.6) * S]);
      for (const [x, y, z] of F)
        o += put(
          y,
          z * 62,
          (yy) => orb(x, yy, z * 58, "fg") + `<circle cx="${N2(x)}" cy="${N2(yy)}" r="${N2(z * 6.5)}" fill="#f8ffc4"/>`,
        );
      const tr = (x, y, z) =>
        put(
          y,
          50 * z,
          (yy) =>
            `<path d="M0,0 C-30,-34 -70,-20 -64,8 C-60,30 -96,36 -126,16" transform="translate(${N2(x)} ${N2(yy)}) scale(${z})" fill="none" stroke="#dcff7a" stroke-opacity=".5" stroke-width="3" stroke-dasharray="1 12" stroke-linecap="round"/>`,
        );
      o +=
        W === 1280
          ? tr(594, 436, 0.9) + tr(902, 450, 0.7)
          : W === 390
            ? tr(196, 350, 0.4)
            : tr(W * 0.37, HH * 0.41, T);
    }
    if (kind === "nlamp") {
      // her stars hung up as lanterns at dusk: they are the only light there is
      df +=
        woodDefs +
        rg("lg", "#ffb04d", 0.62) +
        rg("lf", "#fff0c2", 0.95) +
        `<linearGradient id="th" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#d9a877" stop-opacity="0"/><stop offset=".5" stop-color="#d9a877" stop-opacity=".7"/></linearGradient><radialGradient id="bk"><stop offset="0" stop-color="#ffb45c" stop-opacity=".1"/><stop offset=".86" stop-color="#ffb45c" stop-opacity=".15"/><stop offset="1" stop-color="#ffb45c" stop-opacity="0"/></radialGradient>`;
      for (let k = 0; k < (big ? n * 5 : 6); k++) {
        const e = R(k, 1),
          x = W * (big ? (k % 2 ? 1 - e * e * 0.42 : e * e * 0.42) : e),
          rad = (26 + R(k, 3) * 62) * T;
        o += put((HH * (k + R(k, 2))) / (big ? n * 5 : 6), rad + 4, (yy) => orb(x, yy, rad, "bk"));
      }
      const lantern = wood(-12) + `<circle cx="-4" cy="6" r="66" fill="url(#lf)"/>`;
      const hang = (x, y, z) => {
        const thread = (190 + 130 * z) * T,
          reach = Math.max(255 * z, 82 * z + thread + 4);
        return put(
          y,
          reach,
          (yy) =>
            `<rect x="${N2(x - Math.max(0.6, 1.1 * z))}" y="${N2(yy - 78 * z - thread)}" width="${N2(Math.max(1.2, 2.2 * z))}" height="${N2(thread)}" fill="url(#th)"/>` +
            orb(x, yy, z * 250, "lg") +
            G(x, yy, 0, z, lantern) +
            `<circle cx="${N2(x)}" cy="${N2(yy - 82 * z)}" r="${N2(5 * z)}" fill="none" stroke="#e8c08c" stroke-width="${N2(2.4 * z)}"/>`,
        );
      };
      const L =
        W === 1280
          ? [
              [524, 128, 0.44],
              [604, 446, 0.62],
              [16, 442, 0.98],
              [1262, 356, 1.12],
              [934, 456, 0.4],
            ]
          : W === 390
            ? [
                [129, 76, 0.25],
                [376, 186, 0.46],
                [6, 346, 0.5],
                [206, 352, 0.26],
              ]
            : [
                [W * 0.3, HH * 0.56, T * 1.35],
                [W * 0.62, HH * 0.38, T * 0.78],
                [W * 0.85, HH * 0.68, T * 1],
              ];
      if (big)
        for (let k = 2; k < n; k++)
          L.push(
            [W * (k % 2 ? 0.05 : 0.95), st * (k + 0.7), 1.1 * S],
            [W * (k % 2 ? 0.82 : 0.66), st * (k + 0.95), 0.62 * S],
          );
      for (const q of L) o += hang(...q);
    }
    if (kind === "nsnow") {
      // In tiled mode, the hills and street lamp sit at the bottom of the
      // viewport (`ground()`), leaving quiet night stars in the repeating sky.
      if (!tiled) {
        df +=
          rg("wg", "#ffcf86", 0.6) +
          `<linearGradient id="gl" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="#fff3cf"/><stop offset="1" stop-color="#ffc869"/></linearGradient>`;
        const gy = big ? HH - (PH ? 108 : 134) : HH * 0.84,
          hill = (dy, c, f) =>
            `<path d="M0,${N2(gy + dy * T)} C${N2(W * 0.25)},${N2(gy + (dy + 26 * f) * T)} ${N2(W * 0.45)},${N2(gy + (dy - 34 * f) * T)} ${N2(W * 0.7)},${N2(gy + (dy - 10 * f) * T)} S${N2(W * 0.92)},${N2(gy + (dy + 18 * f) * T)} ${W},${N2(gy + (dy - 10 * f) * T)} V${HH} H0 Z" fill="${c}"/>`;
        o += hill(-18, "#35508a", 1);
        if (big) o += snowLamp(W * (PH ? 0.84 : 0.86), gy - (PH ? 92 : 236), PH ? 0.5 : 1.06, PH ? 190 : 260);
        else o += snowLamp(W * 0.64, HH * 0.42, T * 1.25, 300);
        o += hill(12, "#5f7dbb", -1);
      }
      const N = tiled ? n * (PH ? 14 : 26) : big ? 0 : 34;
      for (let k = 0; k < N; k++) {
        const z = R(k, 3),
          rad = (1 + z * z * (tiled ? 2.1 : 3.4)) * (PH ? 0.8 : 1),
          op = N2((tiled ? 0.18 : 0.4) + z * (tiled ? 0.34 : 0.5));
        o += put(
          HH * R(k, 2),
          rad + 2,
          (yy) => `<circle cx="${N2(W * R(k, 1))}" cy="${N2(yy)}" r="${N2(rad)}" fill="#fff" fill-opacity="${op}"/>`,
        );
      }
      for (let k = 0; k < (tiled ? 0 : big ? 0 : 4); k++)
        o += `<circle cx="${N2(W * R(k, 6))}" cy="${N2(HH * R(k, 7))}" r="${N2((4.5 + R(k, 8) * 3) * T)}" fill="#fff" fill-opacity=".92"/>`;
    }
    if (kind === "ncat") {
      df += rg("mo", "#f8e9b8", 0.26);
      for (let k = 0; k < n * 2; k++) {
        const z = (big ? 1.8 + R(k, 3) * 0.6 : 1.1) * T,
          p = paw("#303039");
        o += put(
          (HH * (k + 0.4)) / (n * 2),
          52 * z,
          (yy) => G(W * (k % 2 ? 0.86 - R(k, 1) * 0.18 : 0.1 + R(k, 1) * 0.2), yy, (R(k, 4) - 0.5) * 70, z, p),
        );
      }
      if (big) {
        const stepPaw = paw("#4c4c58");
        for (let j = 0; j < n; j++) {
          const L = Math.round(W / (62 * S)) + 1;
          for (let i = 0; i < L; i++) {
            const t = i / (L - 1),
              y = st * (j + 0.56) + Math.sin(t * 5 + j * 2) * st * 0.18 + (i % 2 ? 11 : -11) * S,
              rot = (j % 2 ? -90 : 90) + Math.cos(t * 5 + j * 2) * 24 * (j % 2 ? -1 : 1);
            o += put(y, 24 * S, (yy) => G(W * (j % 2 ? 1 - t : t), yy, rot, 0.27 * S, stepPaw));
          }
        }
      }
      for (let k = 0; k < (big ? n * 10 : 8); k++) {
        const rad = (1.2 + R(k, 8) * 1.8) * (PH ? 0.8 : 1);
        o += put(
          HH * R(k, 7),
          rad + 2,
          (yy) => `<circle cx="${N2(W * R(k, 6))}" cy="${N2(yy)}" r="${N2(rad)}" fill="#d9d6e4" fill-opacity=".7"/>`,
        );
      }
      const M = W === 1280 ? [[616, 438, 0.86]] : W === 390 ? [[129, 76, 0.34]] : [[W * 0.78, HH * 0.34, T * 1.15]];
      if (big) for (let k = 1; k < n; k += 2) M.push([W * 0.3, st * (k + 0.9), 1.2 * S]);
      for (const [x, y, z] of M)
        o += put(y, z * 180, (yy) => orb(x, yy, z * 170, "mo") + G(x, yy, -8, z, crescent));
      if (!big) o += G(W * 0.38, HH * 0.97, 0, (1.5 * W) / 360, CATP.sit[1].replace(FUR, MOONCAT));
    }
    return wrapSvg(W, HH, df, o, raw);
  };
  const CE = PH ? 10 : 15,
    cap = (id, w, over) => {
      const qw = Math.max(8, Math.round(w / 8) * 8);
      return once(`cap:${id}:${qw}:${N2(over)}`, () => {
        const m = Math.max(2, Math.round((qw - 16) / (PH ? 24 : 36))),
          xs = [0, ...Array.from({ length: m + 1 }, (_, k) => 7 + ((qw - 14) * k) / m), qw],
          L = xs.length - 1,
          hi = xs.map((x, k) => [
            x,
            k === 0 || k === L ? CE : k === 1 || k === L - 1 ? CE * 0.42 : seed(id, 40 + k) * CE * 0.42,
          ]),
          lo = (f) =>
            xs
              .map((x, k) => [
                x,
                k === 0 || k === L
                  ? CE
                  : CE + over * (k === 1 || k === L - 1 ? 0.5 : 0.2 + seed(id, 70 + k) * 0.95) * f,
              ])
              .reverse();
        const run = (p) =>
            p
              .slice(1)
              .map(([x, y], i) => {
                const [a, b] = p[i],
                  q = (a + x) / 2,
                  e = i === 0 || i === p.length - 2;
                return e
                  ? i === 0
                    ? `Q${N2(a)},${N2(y)} ${N2(x)},${N2(y)}`
                    : `Q${N2(x)},${N2(b)} ${N2(x)},${N2(y)}`
                  : `C${N2(q)},${N2(b)} ${N2(q)},${N2(y)} ${N2(x)},${N2(y)}`;
              })
              .join(" "),
          H = CE + over * 1.3,
          at = (f, c) => `<path d="M0,${CE} ${run(hi)} ${run(lo(f))} Z" fill="${c}"/>`;
        return uri(`0 0 ${N2(qw)} ${N2(H)}`, at(1, "#b9cdf2") + at(0.55, "#fbfdff"));
      });
    };
  const FL = PH ? 420 : 640,
    flakes = (id, n, lo, hi, al) =>
      once("fl" + id, () =>
        uri(
          `0 0 ${FL} ${FL}`,
          Array.from({ length: n }, (_, k) => {
            const r = lo + seed(id, k * 3) ** 2 * (hi - lo),
              x = r + seed(id, k * 3 + 1) * (FL - r * 2),
              y = r + seed(id, k * 3 + 2) * (FL - r * 2);
            return `<circle cx="${N2(x)}" cy="${N2(y)}" r="${N2(r)}" fill="#fff" fill-opacity="${N2(al * (0.6 + seed(id, k + 500) * 0.4))}"/>`;
          }).join(""),
        ),
      );
  const backdrop = (kind, W, HH, raw = false, tiled = false) => {
    if (kind.startsWith("n")) return night(kind, W, HH, raw, tiled);
    const S = PH ? 0.62 : 1,
      R = (a, b) => seed("bd" + kind + a, b),
      n = Math.max(2, Math.round(HH / (PH ? 300 : 360) / 2) * 2),
      st = HH / n,
      put = (y, margin, fn) => wrapAt(tiled, HH, y, margin, fn);
    let o = "",
      df = "";
    const hero = W === 1280 ? [[600, 427, 0.6]] : W === 390 ? [[129, 76, 0.29]] : [];
    const fill = (a) => `<rect width="${W}" height="${HH}" fill="${a}"/>`;
    if (kind === "cat") {
      if (!tiled) o = fill("#e7e7eb");
      const pg0 = W === 1280 || W === 390,
        s0 = pg0 ? S : W / 360,
        bigPaw = paw("#dcdce2");
      // big soft patches, so the grey is not a blank sheet
      for (let k = 0; k < n * 3; k++) {
        const z = (pg0 ? 1.7 + R(k, 3) * 0.6 : 1.1) * s0;
        o += put(
          (HH * (k + 0.35)) / (n * 3),
          52 * z,
          (yy) => G(W * (k % 2 ? 0.9 - R(k, 1) * 0.22 : 0.08 + R(k, 1) * 0.24), yy, (R(k, 4) - 0.5) * 70, z, bigPaw),
        );
      }
      if (pg0) {
        // one thread of wool wandering down the page, and the ball it came from
        const m = Math.max(2, Math.round(HH / (PH ? 400 : 430) / 2) * 2);
        let d = "";
        for (let k = 0; k < m; k++) {
          const f = k % 2,
            X = (t) => N2(f ? W * (1 - t) : W * t),
            y = (HH * (k + (PH ? 0.86 : 0.8))) / m,
            l = f ? 0.34 : 0.6,
            r = (58 * S) / W; // in from one side, one loop, out of the other
          d += put(y, 108 * S, (yy) => {
            const q = (v) => N2(yy + v * S);
            return `M${X(-0.04)},${q(-50)} C${X(0.14)},${q(60)} ${X(l - 0.12)},${q(50)} ${X(l)},${q(0)} C${X(l + r * 1.2)},${q(-44)} ${X(l + r * 0.4)},${q(-92)} ${X(l - r * 0.2)},${q(-72)} C${X(l - r * 1.1)},${q(-46)} ${X(l - r * 0.2)},${q(26)} ${X(l + 0.12)},${q(18)} S${X(0.9)},${q(-70)} ${X(1.04)},${q(-20)}`;
          });
        }
        o += `<path d="${d}" fill="none" stroke="#f2b3ba" stroke-width="${N2(5 * S)}" stroke-linecap="round"/>`;
        // a walk of small prints
        const smallPaw = paw("#b9b9c2");
        for (let j = 0; j < n; j++) {
          const L = Math.round(W / (62 * S)) + 1;
          for (let i = 0; i < L; i++) {
            const t = i / (L - 1),
              y = st * (j + 0.5) + Math.sin(t * 5 + j * 2) * st * 0.2 + (i % 2 ? 11 : -11) * S,
              rot = (j % 2 ? -90 : 90) + Math.cos(t * 5 + j * 2) * 24 * (j % 2 ? -1 : 1);
            o += put(y, 24 * S, (yy) => G(W * (j % 2 ? 1 - t : t), yy, rot, 0.27 * S, smallPaw));
          }
        }
      } else o += G(W * 0.82, HH * 0.3, 0, 0.62 * s0, yarn) + G(W * 0.4, HH * 0.97, 0, 1.5 * s0, CATP.sit[1]);
    } else {
      if (!tiled) {
        const X = SKY[kind];
        df = `<linearGradient id="sk" x1="0" y1="0" x2="0" y2="1"><stop offset="0" stop-color="${X[0]}"/><stop offset="1" stop-color="${X[1]}"/></linearGradient>`;
        o = fill("url(#sk)");
      }
      if (kind === "summer") {
        const whiteCloud = cloud("#ffffff"),
          paleCloud = cloud("#d3f0ff");
        for (let k = 0; k < n * 2; k++) {
          const y = (st / 2) * (k + 0.9),
            l = k % 2,
            z1 = (1.15 + R(k, 3) * 0.8) * S,
            z2 = (0.5 + R(k, 5) * 0.35) * S;
          o +=
            put(
              y + R(k, 2) * 40,
              162 * z1,
              (yy) => G(W * (l ? 0.86 : 0.12) + (R(k, 1) - 0.5) * W * 0.16, yy, 0, z1, whiteCloud),
            ) + put(y - 60 * S, 162 * z2, (yy) => G(W * (0.4 + 0.24 * R(k, 4)), yy, 0, z2, paleCloud));
        }
      }
      if (kind === "sea") {
        const cs = ["#b4e9e2", "#c9f1ec", "#a3e1d9"],
          L = PH ? 78 : 132,
          A = PH ? 9 : 16;
        if (tiled) {
          // Exact 6-wave periods (`lcm(2, 3)`) so both phase and ribbon tint close seamlessly at y = 0 / HH.
          const count = Math.max(6, Math.round(HH / (PH ? 62 : 96) / 6) * 6),
            step = HH / count,
            spans = Math.ceil((W + L * 3) / L),
            forward = ` q${L / 4},${-A * 2} ${L / 2},0 q${L / 4},${A * 2} ${L / 2},0`.repeat(spans),
            backward = ` q${-L / 4},${A * 2} ${-L / 2},0 q${-L / 4},${-A * 2} ${-L / 2},0`.repeat(spans);
          for (let k = -1; k <= count; k++) {
            const y0 = k * step,
              y1 = (k + 1) * step,
              ph0 = (((k % 2) + 2) % 2) * (L / 2),
              ph1 = ((((k + 1) % 2) + 2) % 2) * (L / 2),
              x0 = -L * 2 + ph0,
              x1 = -L * 2 + ph1 + spans * L,
              top = `M${N2(x0)},${N2(y0)}${forward}`,
              color = cs[((k % 3) + 3) % 3];
            o += `<path d="${top} L${N2(x1)},${N2(y1)}${backward} Z" fill="${color}" fill-opacity=".46"/>`;
            if (k >= 0)
              o += `<path d="${top}" fill="none" stroke="#fff" stroke-opacity=".88" stroke-width="${PH ? 3 : 5}" stroke-linecap="round"/>`;
          }
        } else {
          const step = PH ? 62 : 96;
          for (let y = step, k = 0; y < HH + step; y += step, k++) {
            const ph = ((k % 2) * L) / 2;
            let d = `M${-L * 2 + ph},${y}`;
            for (let x = -L * 2 + ph; x < W + L; x += L)
              d += ` q${L / 4},${-A * 2} ${L / 2},0 q${L / 4},${A * 2} ${L / 2},0`;
            o += `<path d="${d} V${N2(HH + 40)} H${-L * 2} Z" fill="${cs[k % 3]}"/><path d="${d}" fill="none" stroke="#fff" stroke-width="${PH ? 3 : 5}" stroke-linecap="round"/>`;
          }
        }
        for (let k = 0; k < n * 4; k++) {
          const l = k % 4,
            x = W * [0.08, 0.56, 0.93, 0.34][l] + (R(k, 1) - 0.5) * 60 * S,
            y = (HH * (k + 0.35)) / (n * 4) + R(k, 2) * 30,
            z = (l % 2 ? 0.7 : 1.35 + R(k, 4) * 0.5) * S,
            sh = shell(["#ffc4b3", "#fff6e6", "#ffdf9e"][k % 3], ["#f79f8c", "#f0cfa6", "#f2bb5c"][k % 3]);
          o += put(y, 64 * z, (yy) => G(x, yy, R(k, 3) * 70 - 35, z, sh));
        }
        for (let k = 0; k < n * 16; k++) {
          const rad = (6 + 16 * R(k, 9)) * S;
          o += put(
            HH * R(k, 8),
            rad + 2,
            (yy) =>
              `<circle cx="${N2(W * R(k, 7))}" cy="${N2(yy)}" r="${N2(rad)}" fill="#fff" fill-opacity="${k % 3 ? 0.35 : 0.75}"/>`,
          );
        }
      }
      if (kind === "ajisai") {
        const pal = [
          ["#b9a5f0", "#cdbdf7", "#c2b0f4", "#dccffb"],
          ["#a3b4f2", "#bccaf9", "#aebdf6", "#cfd9fc"],
          ["#dcaee9", "#ecc9f3", "#e4bbee", "#f4dcf8"],
        ];
        for (let k = 0; k < n * 16; k++) {
          const z = (0.7 + R(k, 9) * 0.8) * S,
            x = N2(W * R(k, 7));
          o += put(
            HH * R(k, 8),
            20 * z,
            (yy) =>
              `<path d="M0,-16 C7,-4 9,2 9,7 A9,9 0 0 1 -9,7 C-9,2 -7,-4 0,-16 Z" fill="#c3d6fb" transform="translate(${x} ${N2(yy)}) scale(${N2(z)})"/>`,
          );
        }
        for (let k = 0; k < n * 5; k++) {
          const l = k % 5,
            x = W * [0.05, 0.95, 0.5, 0.27, 0.76][l],
            y = st * Math.floor(k / 5) + st * [0.3, 0.12, 0.06, 0.86, 0.9][l],
            z = (l < 2 ? 1.45 : 0.95) * S,
            bush = ajisai(pal[k % 3], k);
          o += put(y, 145 * z, (yy) => G(x, yy, 0, z, bush));
        }
      }
      const many = { spring: 13, summer: 0, wood: 0, winter: 9, sea: 0, clover: 12, ajisai: 0 }[kind] * n,
        big = { spring: 1.75, wood: 1.45, winter: 1.1, clover: 1.5 }[kind];
      for (let k = 0; k < many; k++) {
        const col = k % 4,
          x = W * ((col + 0.5) / 4 + (R(k, 1) - 0.5) * 0.25),
          y = (HH * (k + R(k, 2))) / many,
          z = (k % 5 === 0 ? big : 0.32 + R(k, 3) * 0.5) * S,
          r = R(k, 4) * 360;
        o += put(y, 92 * z, (yy) =>
          kind === "spring"
            ? k % 5 === 0
              ? G(x, yy, r, z, sakura("#ffc3d6", "#f08db0"))
              : k % 2
                ? G(x, yy, r, z * 0.95, `<path d="${PET}" fill="#ffb0c9"/>`)
                : G(x, yy, r, z * 0.8, sakura("#ffffff", "#f6a5c0"))
            : kind === "clover"
              ? k % 6 === 4
                ? G(x, yy, 0, z * 0.9, puff)
                : G(
                    x,
                    yy,
                    (r - 180) * 0.4,
                    z,
                    clover(
                      ["#a6dcae", "#bde7bf", "#93d3a2"][k % 3],
                      ["#86c894", "#9fd6a6", "#78bd8a"][k % 3],
                      k % 5 === 0,
                    ),
                  )
              : G(x, yy, r, z, flake(k % 2 ? "#ffffff" : "#bcd4f3")),
        );
      }
      if (kind === "winter")
        for (let k = 0; k < n * 34; k++) {
          const rad = (4 + 8 * R(k, 9)) * S;
          o += put(
            HH * R(k, 8),
            rad + 2,
            (yy) => `<circle cx="${N2(W * R(k, 7))}" cy="${N2(yy)}" r="${N2(rad)}" fill="#fff"/>`,
          );
        }
    }
    if (kind === "wood") {
      const gx = PH ? 98 : 172,
        ny = tiled ? Math.max(6, Math.round(HH / (PH ? 92 : 150) / 2) * 2) : Math.ceil(HH / (PH ? 92 : 150)) + 1,
        gy = tiled ? HH / ny : PH ? 92 : 150,
        nx = Math.ceil(W / gx) + 1; // a whole table of stars she has carved: small enough to show whole between covers
      for (let j = 0; j < ny; j++)
        for (let i = 0; i < nx; i++) {
          const k = j * nx + i,
            m = (i + j * 2) % 5,
            x = (i + (j % 2 ? 0.5 : 0)) * gx - gx * 0.2 + (R(k, 1) - 0.5) * gx * 0.3,
            y = (j + (tiled ? 0.5 : 0)) * gy + (R(k, 2) - 0.5) * gy * 0.34,
            t = (R(k, 3) - 0.5) * 44;
          if (
            hero.some(([a, b, z]) => {
              const dy = tiled ? Math.min(Math.abs(b - y), HH - Math.abs(b - y)) : Math.abs(b - y);
              return Math.hypot(a - x, dy) < z * 85 + (PH ? 36 : 62);
            })
          )
            continue;
          const item =
            m === 1
              ? [t * 3, (0.4 + R(k, 4) * 0.12) * S, momiji(["#ffb488", "#ffa893", "#fbc873"][k % 3])]
              : m === 3
                ? [0, (0.4 + R(k, 4) * 0.1) * S, wood(t)]
                : [0, (0.56 + R(k, 4) * 0.2) * S, wood(t, true)];
          o += put(y, 110 * item[1], (yy) => G(x, yy, item[0], item[1], item[2]));
        }
      for (const [x, y, z] of hero) {
        const star = wood(5);
        o += put(y, 110 * z, (yy) => G(x, yy, 0, z, star));
      }
    }
    return wrapSvg(W, HH, df + (kind === "wood" ? woodDefs : ""), o, raw);
  };
  // Small cutouts of the same illustrations for the palette transition.
  const motifs = {
    spring: () => `<g transform="translate(0 34)"><path d="${PET}" fill="#ff9fbe"/></g>`,
    summer: () => `<g transform="translate(-4 24) scale(.42)">${cloud("#ffffff")}</g>`,
    sea: () => `<g transform="scale(.82)">${shell("#ffd08a", "#eeb05c")}</g>`,
    clover: () => `<g transform="scale(.6)">${clover("#86cc92", "#64b473", true)}</g>`,
    wood: () => wood(0).replace("scale(.25)", "scale(.13)"),
    ajisai: () => floret(0, 0, 20, 1.2, "#b79cf0"),
    winter: () => `<g transform="scale(.6)">${flake("#ffffff")}</g>`,
    cat: () => `<g transform="translate(0 -4)">${paw(FUR)}</g>`,
    nspring: () => `<g transform="translate(0 34)"><path d="${PET}" fill="#ffb9d3"/></g>`,
    nsky: () => twink("#fff2c9"),
    nrain: () => floret(0, 0, 20, 1.2, "#a592f0"),
    nsea: () => `<defs>${jellyDefs}</defs><g transform="translate(0 -10) scale(.62)">${jelly}</g>`,
    nfire: () => `<defs>${rg("fg", "#dcff7a", 0.75)}</defs>${orb(0, 0, 56, "fg")}<circle r="9" fill="#f8ffc4"/>`,
    nlamp: () => `<defs>${woodDefs}</defs>` + wood(0).replace("scale(.25)", "scale(.13)"),
    nsnow: () => `<g transform="scale(.6)">${flake("#f2f6ff")}</g>`,
    ncat: () => `<g transform="translate(0 -4)">${paw(MOONCAT)}</g>`,
  };
  const kindOf = (accent, dark) => (scenes[accent] ?? scenes.blue)[Number(dark)];
  return {
    preview(accent, dark) {
      const kind = kindOf(accent, dark);
      const wide = accent === "sky" || accent === "amber";
      const [w, h] = wide ? (PH ? [420, 330] : [900, 620]) : PH ? [190, 150] : [330, 230];
      return once("preview-" + kind, () => backdrop(kind, w, h, false, false));
    },
    motif(accent, dark) {
      const kind = kindOf(accent, dark);
      return once("bit" + kind, () =>
        uri("-60 -60 120 120", (kind === "wood" ? `<defs>${woodDefs}</defs>` : "") + motifs[kind]()),
      );
    },
    sky(accent, dark) {
      return SKY[kindOf(accent, dark)];
    },
    frameColor(accent, dark) {
      return FRAMES[kindOf(accent, dark)];
    },
    ground(accent, dark, raw = false) {
      if (kindOf(accent, dark) !== "nsnow") return undefined;
      return once("ground-nsnow-" + Number(raw), () => snowGround(raw));
    },
    background(accent, dark, height, raw = false) {
      return backdrop(kindOf(accent, dark), PH ? 390 : 1280, height, raw, true);
    },
    cats: catSpots,
    cap,
    flakes,
    clear() {
      cache.clear();
    },
  };
}
