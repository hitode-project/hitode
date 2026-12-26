import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { illustrations } from "./collage-art.js";
import {
  COLLAGE_GEARS,
  collageGearIndex,
  gearToScale,
  paperOffset,
  rowRange,
  scaleToGear,
  snapCollageScale,
  stickers,
  stickerTraits,
} from "./collage.ts";
import { captureCurtain, CollagePinch, waveEase, waveMaxRadius } from "./collage-motion.ts";
import { deferCoverExit, gridZoom, holdCovers } from "./grid-zoom.ts";

const items = Array.from({ length: 80 }, (_, index) => ({
  id: String(index),
  ratio: [5 / 7, 1.65, 1, 0.45, 2.2][index % 5]!,
}));

test("mixed stickers fit the board and keep their tilt across zoom and reorder", () => {
  for (const width of [276, 360, 816, 1460]) {
    const layout = (games: typeof items, zoom: number) =>
      stickers(games, width, width < 700, false, true, true, zoom);
    const small = layout(items, 0.65);
    const large = layout(items, 1.55);
    assert.ok(large.height > small.height);
    assert.deepEqual(
      small.positions.map((p) => p.tilt),
      layout(items.slice().reverse(), 1)
        .positions.map((p) => p.tilt)
        .reverse(),
    );
    for (const { positions, height, border } of [small, large]) {
      assert.equal(positions.length, items.length);
      for (const [i, p] of positions.entries()) {
        assert.ok(p.x >= 0 && p.x + p.w + 2 * border <= width + 0.001);
        assert.ok(p.y >= 0 && p.y + p.h + 2 * border <= height);
        assert.ok(Math.abs(p.w / p.h - items[i]!.ratio) < 0.001);
        assert.ok(p.tilt !== 0);
        assert.equal(p.tilt, small.positions[i]!.tilt);
      }
    }
  }
});

test("aligned stickers share the bottom edge of each row and keep their aspect ratios", () => {
  const { positions } = stickers(items, 1024, false, true, false, true);
  for (const [i, p] of positions.entries()) {
    assert.equal(p.tilt, 0);
    assert.ok(Math.abs(p.w / p.h - items[i]!.ratio) < 0.001);
    const prev = positions[i - 1];
    if (prev?.row === p.row) {
      assert.ok(prev.x + prev.w < p.x);
      assert.ok(Math.abs(prev.y + prev.h - p.y - p.h) < 0.001);
    }
  }
});

test("each accent has a distinct scalable day and night illustration at both widths", () => {
  const css = readFileSync(new URL("../collage.css", import.meta.url), "utf8");
  for (const phone of [true, false]) {
    const art = illustrations(phone);
    const scenes = new Set<string>();
    for (const accent of ["blue", "sky", "teal", "green", "amber", "pink", "violet", "graphite"] as const) {
      for (const dark of [false, true]) {
        const [skyTop, skyBottom] = art.sky(accent, dark);
        const theme = dark ? "dark" : "light";
        const block = css.split(`:root[data-accent="${accent}"][data-theme="${theme}"]`)[1]?.split("}")[0] ?? "";
        assert.ok(block.includes(`--sky-top: ${skyTop};`), `${accent} ${theme} --sky-top matches collage.css`);
        assert.ok(block.includes(`--sky-bottom: ${skyBottom};`), `${accent} ${theme} --sky-bottom matches collage.css`);
        assert.ok(block.includes(`--frame: ${art.frameColor(accent, dark)};`), `${accent} ${theme} --frame matches collage.css`);

        const thumbnail = decodeURIComponent(art.preview(accent, dark));
        assert.ok(thumbnail.includes("viewBox="));
        // Standalone palette thumbnails keep their own sky backdrop rect.
        assert.match(thumbnail, /<rect width="\d+" height="\d+"/);
        assert.doesNotMatch(thumbnail, /NaN|undefined|Infinity|href="https?:/);

        const motif = decodeURIComponent(art.motif(accent, dark));
        assert.ok(motif.includes("viewBox="));
        assert.doesNotMatch(motif, /NaN|undefined|Infinity|href="https?:/);

        const scene = decodeURIComponent(art.background(accent, dark, 950));
        assert.ok(scene.includes('viewBox="0 0 ' + (phone ? 390 : 1280) + ' 950"'));
        // Tiled backgrounds are transparent motif layers over the viewport sky gradient.
        assert.doesNotMatch(scene, /<rect width="(390|1280)" height="950"/);
        assert.doesNotMatch(scene, /NaN|undefined|Infinity|href="https?:/);
        const svg = art.background(accent, dark, 950, true);
        assert.equal(scene, 'url("data:image/svg+xml,' + svg + '")');
        scenes.add(scene);

        const ground = art.ground(accent, dark, true);
        if (accent === "blue" && dark) {
          assert.ok(ground && ground.ratio > 0);
          assert.ok(ground.svg.includes("viewBox="));
          assert.doesNotMatch(ground.svg, /NaN|undefined|Infinity/);
        } else {
          assert.equal(ground, undefined);
        }
      }
    }
    assert.equal(scenes.size, 16);
  }
});

test("collage pinch keeps the initial spread, while column zoom waits for a deliberate gesture", () => {
  for (const continuous of [true, false]) {
    const node = new EventTarget();
    const scales: number[] = [];
    let ends = 0;
    const action = gridZoom(node as HTMLElement, {
      continuous, enabled: true, onpinch: (scale) => scales.push(scale), onend: () => ends++,
    });
    const touch = (type: string, span: number) => {
      const touches = span ? [{ clientX: 0, clientY: 0 }, { clientX: span, clientY: 0 }] : [];
      node.dispatchEvent(Object.assign(new Event(type, { cancelable: true }), { touches }));
    };
    touch("touchstart", 100);
    touch("touchmove", 102);
    assert.deepEqual(scales, []);
    touch("touchmove", 106);
    assert.deepEqual(scales, continuous ? [1.06 ** 0.75] : []);
    touch("touchmove", 130);
    assert.equal(scales.at(-1), continuous ? 1.3 ** 0.75 : 1);
    touch("touchcancel", 0);
    touch("touchend", 0);
    assert.equal(ends, 1);
    action?.destroy?.();
  }
});

test("collage wheel zoom limits large notches and preserves small trackpad steps", () => {
  const node = new EventTarget();
  const scales: number[] = [];
  const action = gridZoom(node as HTMLElement, {
    enabled: true, continuous: true, onpinch: (scale) => scales.push(scale), onend: () => {},
  });
  for (const deltaY of [-100, 100, -1]) {
    const event = Object.assign(new Event("wheel", { cancelable: true }), { ctrlKey: true, deltaY });
    node.dispatchEvent(event);
    assert.ok(event.defaultPrevented);
  }
  action?.destroy?.();
  assert.ok(scales[0]! > 1.1 && scales[0]! < 1.2);
  assert.ok(Math.abs(scales[1]! - 1) < 1e-10);
  assert.ok(Math.abs(scales[2]! - Math.exp(0.01)) < 1e-10);
});

test("cached sticker geometry and row culling match a full scan across breakpoints", () => {
  const cached = items.map((item) => ({ ...item, traits: stickerTraits(item.id) }));
  for (const width of [276, 620, 701, 1260]) {
    for (const density of [0.65, 1, 1.55]) {
      for (const tidy of [false, true]) {
        const args = [width, width <= 700, tidy, true, width > 700, density] as const;
        const layout = stickers(cached, ...args);
        assert.deepEqual(layout, stickers(items, ...args));
        const { positions, border, height } = layout;
        for (let top = -500; top < height + 500; top += 97) {
          const bottom = top + 412;
          const { start, end } = rowRange(layout, top, bottom);
          const visible = (p: (typeof positions)[number]) => p.y + p.h + 2 * border >= top && p.y <= bottom;
          assert.deepEqual(positions.slice(start, end).filter(visible), positions.filter(visible));
        }
      }
    }
  }
});

test("paper stays anchored when a reflow scrolls across multiple tiles", () => {
  for (const height of [1065, 2914, 3600]) {
    for (const delta of [0, 1, -1, 2546, -1521, -18.5, height * 3, -height * 4, height * 6 + 22]) {
      const offset = paperOffset(delta, height);
      assert.ok(offset <= 0 && offset > -height);
      assert.ok(Number.isInteger((delta - offset) / height));
      for (const scene of [568, 936, 8742, 14733]) {
        const count = Math.ceil((scene - offset) / height);
        assert.ok(offset + count * height >= scene);
      }
    }
  }
});

test("gridZoom tracks initial touch identifiers across a third finger and ends on disable or destroy", () => {
  const node = new EventTarget();
  const scales: number[] = [];
  let ends = 0;
  const action = gridZoom(node as HTMLElement, {
    continuous: true, enabled: true, onpinch: (scale) => scales.push(scale), onend: () => ends++,
  });
  const dispatch = (type: string, touches: { identifier: number; clientX: number; clientY: number }[]) => {
    node.dispatchEvent(Object.assign(new Event(type, { cancelable: true }), { touches }));
  };
  dispatch("touchstart", [
    { identifier: 1, clientX: 0, clientY: 0 },
    { identifier: 2, clientX: 100, clientY: 0 },
  ]);
  dispatch("touchmove", [
    { identifier: 1, clientX: 0, clientY: 0 },
    { identifier: 2, clientX: 120, clientY: 0 },
  ]);
  // Adding a distant 3rd finger must not change the tracked 2-finger span.
  dispatch("touchmove", [
    { identifier: 1, clientX: 0, clientY: 0 },
    { identifier: 2, clientX: 120, clientY: 0 },
    { identifier: 3, clientX: 600, clientY: 0 },
  ]);
  assert.equal(scales.length, 2);
  assert.equal(scales[0], scales[1]);
  // Lifting one of the original fingers ends the gesture even if two fingers remain.
  dispatch("touchend", [
    { identifier: 2, clientX: 120, clientY: 0 },
    { identifier: 3, clientX: 600, clientY: 0 },
  ]);
  assert.equal(ends, 1);

  // Disabling mid-gesture ends cleanly.
  dispatch("touchstart", [
    { identifier: 4, clientX: 0, clientY: 0 },
    { identifier: 5, clientX: 100, clientY: 0 },
  ]);
  dispatch("touchmove", [
    { identifier: 4, clientX: 0, clientY: 0 },
    { identifier: 5, clientX: 110, clientY: 0 },
  ]);
  action?.update?.({ continuous: true, enabled: false, onpinch: (scale) => scales.push(scale), onend: () => ends++ });
  assert.equal(ends, 2);

  // Destroying mid-gesture ends cleanly.
  action?.update?.({ continuous: true, enabled: true, onpinch: (scale) => scales.push(scale), onend: () => ends++ });
  dispatch("touchstart", [
    { identifier: 6, clientX: 0, clientY: 0 },
    { identifier: 7, clientX: 100, clientY: 0 },
  ]);
  dispatch("touchmove", [
    { identifier: 6, clientX: 0, clientY: 0 },
    { identifier: 7, clientX: 110, clientY: 0 },
  ]);
  action?.destroy?.();
  assert.equal(ends, 3);
});

test("collage cats use compositor translate and snow caps quantize widths into cached buckets", () => {
  const art = illustrations(false);
  const layout = stickers(items.slice(0, 12), 1024, false, false, true, true, 1);
  const positions = Object.fromEntries(items.slice(0, 12).map((item, i) => [item.id, layout.positions[i]!]));
  const cats = art.cats(items.slice(0, 12), positions, layout.border, false);
  assert.ok(cats.length > 0);
  for (const cat of cats) {
    assert.ok(cat.s.includes("left:0;top:0;translate:"));
    assert.doesNotMatch(cat.s, /NaN|undefined/);
  }
  const a = art.cap("g1", 159, 12);
  const b = art.cap("g1", 162, 12);
  assert.equal(a, b);
  assert.ok(decodeURIComponent(a).includes('viewBox="0 0 160 '));
});

test("collage density gears round-trip logarithmically and snap legacy scales", () => {
  for (const [index, gear] of COLLAGE_GEARS.entries()) {
    assert.ok(Math.abs(scaleToGear(gear) - index) < 1e-12);
    assert.ok(Math.abs(gearToScale(index) - gear) < 1e-12);
    assert.equal(collageGearIndex(gear), index);
    assert.equal(snapCollageScale(gear), gear);
  }
  for (let g = -0.6; g <= COLLAGE_GEARS.length - 0.4; g += 0.17) {
    assert.ok(Math.abs(scaleToGear(gearToScale(g)) - g) < 1e-9);
  }
  assert.equal(snapCollageScale(0.66), 0.65);
  assert.equal(snapCollageScale(0.83), 0.8);
  assert.equal(snapCollageScale(1.05), 1);
  assert.equal(snapCollageScale(1.22), 1.25);
  assert.equal(snapCollageScale(1.5), 1.55);
  assert.equal(snapCollageScale(Number.NaN), 1);
});

test("wave curtain easing is strictly monotonic and max radius clears all viewport corners", () => {
  assert.equal(waveEase(0), 0);
  assert.equal(waveEase(1), 1);
  let prev = 0;
  for (let step = 1; step <= 200; step++) {
    const cur = waveEase(step / 200);
    assert.ok(cur > prev, `waveEase must increase monotonically at step ${step}`);
    prev = cur;
  }
  for (const [w, h] of [[873, 393], [1280, 800], [390, 844]] as const) {
    for (const origin of [{ x: 0, y: 0 }, { x: w, y: 0 }, { x: 760, y: 165 }, { x: w / 2, y: h / 2 }]) {
      const r = waveMaxRadius(origin, w, h) * (1 - 0.035);
      for (const [cx, cy] of [[0, 0], [w, 0], [0, h], [w, h]] as const) {
        assert.ok(r > Math.hypot(cx - origin.x, cy - origin.y));
      }
    }
  }
});

test("captureCurtain reverses layer draw order under destination-over on interrupted waves", () => {
  const ops: string[] = [];
  const ctx = {
    globalCompositeOperation: "source-over",
    fillStyle: "",
    createLinearGradient: () => ({ addColorStop() {} }),
    fillRect() {
      ops.push(`${this.globalCompositeOperation}:sky`);
    },
    drawImage(source: { kind: string }, _x: number, y: number) {
      ops.push(`${this.globalCompositeOperation}:${source.kind}@${y}`);
    },
  } as unknown as CanvasRenderingContext2D;

  const snapshot = {
    sky: ["#0f1936", "#263f72"] as const,
    paper: { kind: "paper" } as unknown as CanvasImageSource,
    tileHeight: 600,
    offsetY: -200,
    ground: { img: { kind: "ground" } as unknown as CanvasImageSource, ratio: 2 },
  };

  captureCurtain(ctx, 800, 700, snapshot, false);
  assert.deepEqual(ops, [
    "source-over:sky",
    "source-over:paper@-200",
    "source-over:paper@400",
    "source-over:ground@300",
  ]);

  ops.length = 0;
  captureCurtain(ctx, 800, 700, snapshot, true);
  assert.deepEqual(ops, [
    "destination-over:ground@300",
    "destination-over:paper@-200",
    "destination-over:paper@400",
    "destination-over:sky",
  ]);
});

test("pinch keeps decoded covers through reversals and rechecks only outstanding exits on release", () => {
  const shelf = {} as HTMLElement;
  const other = {} as HTMLElement;
  const finish = holdCovers(shelf);
  let checks = 0;
  const recheck = () => checks++;
  const returned = () => assert.fail("a visible cover needs no recheck");
  assert.equal(deferCoverExit(other, recheck), undefined);
  deferCoverExit(shelf, recheck);
  deferCoverExit(shelf, recheck);
  deferCoverExit(shelf, returned)?.delete(returned);
  assert.equal(checks, 0);
  finish();
  assert.equal(checks, 1);
  assert.equal(deferCoverExit(shelf, recheck), undefined);
});

test("CollagePinch steps through discrete gears, culls off-screen cards, and reverses immediately at limits", () => {
  const frames: FrameRequestCallback[] = [];
  const prevRaf = globalThis.requestAnimationFrame;
  const prevCaf = globalThis.cancelAnimationFrame;
  const prevStyle = globalThis.getComputedStyle;
  let now = 100;
  globalThis.requestAnimationFrame = (cb) => (frames.push(cb), frames.length);
  globalThis.cancelAnimationFrame = () => {};
  globalThis.getComputedStyle = () => ({ paddingBottom: "140px" }) as unknown as CSSStyleDeclaration;

  try {
    const width = 358;
    const build = (gear: number) => stickers(items, width, true, false, true, false, COLLAGE_GEARS[gear]);
    const initial = build(2);
    const cards = items.map(() => {
      const cover = { style: { scale: "", borderRadius: "" } };
      const paper = { firstElementChild: cover, style: { borderRadius: "" } };
      return {
        cover, paper,
        firstElementChild: { firstElementChild: paper },
        style: {
          transform: "",
          transformOrigin: "",
          willChange: "",
        },
      };
    });
    const classes = new Set<string>();
    const grid = {
      children: cards,
      classList: { add: (c: string) => classes.add(c), remove: (c: string) => classes.delete(c) },
      getAnimations: () => [],
      getBoundingClientRect: () => ({ left: 16, top: 80, width, height: initial.height }),
      closest: () => ({}),
    } as unknown as HTMLElement;
    const scroller = {
      scrollTop: 0,
      clientHeight: 640,
      getBoundingClientRect: () => ({ left: 0, top: 0, bottom: 640, width: 390, height: 640 }),
    } as unknown as HTMLElement;

    let restedGear = -1;
    let restedScroll = -1;
    let ticks = 0;
    const pinch = new CollagePinch(
      grid,
      scroller,
      2,
      initial,
      width,
      true,
      build,
      (gear, scrollTop, clear) => {
        restedGear = gear;
        restedScroll = scrollTop;
        clear();
      },
      () => ticks++,
    );

    const flush = () => {
      while (frames.length) {
        const cb = frames.shift()!;
        now += 16;
        cb(now);
      }
    };

    // Small spread stays on gear 2 (1.0x) while flexing visible cards only.
    pinch.pull(1.08, { x: 180, y: 220 });
    flush();
    assert.equal(ticks, 0);
    assert.ok(classes.has("zoomable"));
    const touchedDuringFlex = cards.filter((c) => c.style.transform !== "").length;
    assert.ok(touchedDuringFlex > 0 && touchedDuringFlex < cards.length, "off-screen cards stay untouched");

    // Deliberate spread crosses hysteresis into gear 3 (1.25x) with a haptic tick.
    pinch.pull(1.25, { x: 180, y: 220 });
    flush();
    assert.equal(ticks, 1);
    const activeCard = cards.find((c) => c.style.transform !== "")!;
    const scaleMatch = /scale\(([^,]+),\s*([^)]+)\)/.exec(activeCard.style.transform);
    assert.ok(scaleMatch);
    const meanScale = (Number(scaleMatch[1]) + Number(scaleMatch[2])) * 0.5;
    const p = initial.positions[cards.indexOf(activeCard)]!;
    const [x, y] = activeCard.cover.style.scale.split(" ").map(Number);
    const borderX = initial.border + p.w * (1 - (x || 1)) / 2;
    const borderY = initial.border + p.h * (1 - (y || 1)) / 2;
    assert.ok(Math.abs(borderX * meanScale - initial.border) < 0.08);
    assert.ok(Math.abs(borderY * meanScale - initial.border) < 0.08);
    assert.ok(Math.abs((parseFloat(activeCard.paper.style.borderRadius) || 14) * meanScale - 14) <= 0.25);

    // Long wheel burst far past max gear (gear 4 = 1.55x), then immediate reversal by one notch.
    pinch.pull(10, { x: 180, y: 220 });
    assert.equal(ticks, 2);
    pinch.pull(10 / 1.45, { x: 180, y: 220 });
    assert.equal(ticks, 3);
    pinch.release();
    flush();

    assert.equal(restedGear, 3);
    assert.ok(restedScroll >= 0);
    assert.equal(classes.has("zoomable"), false);
    assert.ok(cards.every((c) => !c.style.transform && !c.cover.style.scale && !c.paper.style.borderRadius && !c.cover.style.borderRadius));
  } finally {
    globalThis.requestAnimationFrame = prevRaf;
    globalThis.cancelAnimationFrame = prevCaf;
    globalThis.getComputedStyle = prevStyle;
  }
});
