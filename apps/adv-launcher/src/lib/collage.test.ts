import assert from "node:assert/strict";
import test from "node:test";
import { illustrations } from "./collage-art.js";
import { stickers, rowRange, stickerTraits, paperOffset } from "./collage.ts";
import { gridZoom } from "./grid-zoom.ts";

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
  for (const phone of [true, false]) {
    const art = illustrations(phone);
    const scenes = new Set<string>();
    for (const accent of ["blue", "sky", "teal", "green", "amber", "pink", "violet", "graphite"] as const) {
      for (const dark of [false, true]) {
        const thumbnail = decodeURIComponent(art.preview(accent, dark));
        assert.ok(thumbnail.includes("viewBox="));
        assert.doesNotMatch(thumbnail, /NaN|undefined|Infinity|href="https?:/);
        const motif = decodeURIComponent(art.motif(accent, dark));
        assert.ok(motif.includes("viewBox="));
        assert.doesNotMatch(motif, /NaN|undefined|Infinity|href="https?:/);
        const scene = decodeURIComponent(art.background(accent, dark, 950));
        assert.ok(scene.includes('viewBox="0 0 ' + (phone ? 390 : 1280) + ' 950"'));
        assert.doesNotMatch(scene, /NaN|undefined|Infinity|href="https?:/);
        const svg = art.background(accent, dark, 950, true);
        assert.equal(scene, 'url("data:image/svg+xml,' + svg + '")');
        scenes.add(scene);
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
