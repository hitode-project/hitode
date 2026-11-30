import assert from "node:assert/strict";
import test from "node:test";
import { attachControl, suppressLongPress, tap } from "./tap.ts";
import { arrange, drawerEdgeInset, preferredDrawerSide } from "./touch-layout.ts";
import type { GameLayout } from "./screen.svelte.ts";

test("iOS controls stay outside system gesture strips", () => {
  const layout: GameLayout = {
    width: 900, height: 400, game: { x: 130, y: 0, width: 640, height: 400 },
    cutouts: [], cornerRadius: 0, gestures: { left: 30, right: 42, top: 0, bottom: 24 },
  };
  const placement = arrange(layout);
  assert.equal(placement.kind, "side");
  if (placement.kind !== "side") return;
  assert.equal(placement.left.x, 30);
  assert.equal(placement.right.x + placement.right.width, 858);
  assert.equal(placement.left.y + placement.left.height, 376);
});

test("Android controls keep both black bars despite system gesture strips", () => {
  const layout: GameLayout = {
    width: 740, height: 480, game: { x: 50, y: 0, width: 640, height: 480 },
    cutouts: [], cornerRadius: 0, gestures: { left: 24, right: 30, top: 0, bottom: 24 },
  };
  const placement = arrange(layout, true);
  assert.equal(placement.kind, "side");
  assert.deepEqual(placement.left, { x: 6, y: 6, width: 40, height: 468 });
  assert.deepEqual(placement.right, { x: 694, y: 6, width: 40, height: 468 });
});

test("each side keeps its controls when its black bar still fits", () => {
  const layout: GameLayout = {
    width: 740, height: 480, game: { x: 50, y: 0, width: 640, height: 480 },
    cutouts: [], cornerRadius: 0, gestures: { left: 8, right: 24, top: 0, bottom: 24 },
  };

  const left = arrange(layout);
  assert.equal(left.kind, "float");
  assert.deepEqual(left.left, { x: 8, y: 6, width: 38, height: 450 });
  assert.equal(left.right, null);

  const right = arrange({ ...layout, gestures: { ...layout.gestures, left: 24, right: 8 } });
  assert.equal(right.kind, "float");
  assert.equal(right.left, null);
  assert.deepEqual(right.right, { x: 694, y: 6, width: 38, height: 450 });
});

test("an edge button commits only an uncancelled tap", () => {
  let actions = 0;
  const button = tap(() => actions++);
  const touch = (x: number) => ({
    pointerId: 1, pointerType: "touch", isPrimary: true, clientX: x, clientY: 20,
  }) as PointerEvent;
  const click = { detail: 1 } as MouseEvent;
  button.onpointerdown(touch(3));
  assert.equal(actions, 0);
  button.onpointerup(touch(6));
  button.onclick(click);
  assert.equal(actions, 1);

  button.onpointerdown(touch(3));
  button.onpointermove(touch(30));
  button.onpointerup(touch(3));
  button.onclick(click);
  assert.equal(actions, 1);

  button.onpointerdown(touch(3));
  button.onpointercancel(touch(4));
  button.onclick(click);
  assert.equal(actions, 1);
  button.onclick({ detail: 0 } as MouseEvent);
  assert.equal(actions, 2);
});

test("preferredDrawerSide avoids a right-edge camera and computes cutout clearance", () => {
  const base: GameLayout = {
    width: 844, height: 390, game: { x: 112, y: 0, width: 620, height: 390 },
    cutouts: [], cornerRadius: 44, gestures: { left: 0, right: 0, top: 0, bottom: 21 },
  };
  assert.equal(preferredDrawerSide(null), "right");
  assert.equal(preferredDrawerSide(base), "right");
  assert.equal(drawerEdgeInset(base, "left"), 0);
  assert.equal(drawerEdgeInset(base, "right"), 0);

  // Dynamic Island on the right edge (clockwise landscape) -> default drawer to left.
  const rightCam: GameLayout = {
    ...base,
    cutouts: [{ x: 785, y: 132, width: 48, height: 126 }],
  };
  assert.equal(preferredDrawerSide(rightCam), "left");
  assert.equal(drawerEdgeInset(rightCam, "left"), 0);
  assert.equal(drawerEdgeInset(rightCam, "right"), 59);

  // Dynamic Island on the left edge (counter-clockwise landscape) -> default drawer to right.
  const leftCam: GameLayout = {
    ...base,
    cutouts: [{ x: 11, y: 132, width: 48, height: 126 }],
  };
  assert.equal(preferredDrawerSide(leftCam), "right");
  assert.equal(drawerEdgeInset(leftCam, "left"), 59);
  assert.equal(drawerEdgeInset(leftCam, "right"), 0);
});

test("attachControl handles holds, edge promotion, tap-only mode, and unmount cleanup", async () => {
  const listeners = new Map<string, (event: Event) => void>();
  let touchStartPassive: boolean | undefined;
  const dataset: Record<string, string> = {};
  const captured = new Set<number>();
  const fakeNode = {
    dataset,
    isConnected: true,
    setPointerCapture(id: number) { captured.add(id); },
    hasPointerCapture(id: number) { return captured.has(id); },
    addEventListener(type: string, fn: (event: Event) => void, opts?: AddEventListenerOptions) {
      listeners.set(type, fn);
      if (type === "touchstart") touchStartPassive = opts?.passive;
    },
    removeEventListener(type: string, fn: (event: Event) => void) {
      if (listeners.get(type) === fn) listeners.delete(type);
    },
  } as unknown as Element;

  const fire = (type: string, id: number, x: number, y = 20) => {
    const fn = listeners.get(type);
    assert.ok(fn, `listener for ${type} should be attached`);
    fn({
      pointerId: id,
      pointerType: "touch",
      isPrimary: true,
      clientX: x,
      clientY: y,
      preventDefault() {},
    } as unknown as Event);
  };

  const states: boolean[] = [];
  let tapOnly = false;
  let taps = 0;
  const detach = attachControl({
    isEdge: (event) => event.clientX < 24,
    isTapOnly: () => tapOnly,
    onTap: () => taps++,
    onChange: (down) => states.push(down),
    edgeHoldMs: 25,
    tapPulseMs: 20,
  })(fakeNode);

  assert.equal(touchStartPassive, false);

  // Outside the Android gesture strip: presses immediately and releases on lift.
  fire("pointerdown", 1, 40);
  assert.deepEqual(states, [true]);
  assert.equal(dataset.pressed, "true");
  fire("pointerup", 1, 40);
  assert.deepEqual(states, [true, false]);
  assert.equal(dataset.pressed, undefined);

  // Inside the Android gesture strip: an inward swipe sends nothing.
  states.length = 0;
  fire("pointerdown", 2, 6);
  assert.deepEqual(states, []);
  fire("pointermove", 2, 24);
  await new Promise((r) => setTimeout(r, 40));
  fire("pointerup", 2, 24);
  assert.deepEqual(states, []);

  // Inside the Android gesture strip: a quick stationary tap pulses on lift.
  fire("pointerdown", 3, 6);
  fire("pointerup", 3, 8);
  assert.deepEqual(states, [true]);
  await new Promise((r) => setTimeout(r, 35));
  assert.deepEqual(states, [true, false]);

  // Inside the Android gesture strip: holding stationary promotes to a sustained hold.
  states.length = 0;
  fire("pointerdown", 4, 6);
  assert.deepEqual(states, []);
  await new Promise((r) => setTimeout(r, 40));
  assert.deepEqual(states, [true]);
  assert.equal(dataset.pressed, "true");
  fire("pointermove", 4, 30);
  assert.deepEqual(states, [true]);
  fire("pointerup", 4, 30);
  assert.deepEqual(states, [true, false]);
  assert.equal(dataset.pressed, undefined);

  // Losing pointer capture during the edge-hold delay cancels promotion cleanly.
  states.length = 0;
  fire("pointerdown", 5, 6);
  captured.delete(5);
  fire("lostpointercapture", 5, 6);
  await new Promise((r) => setTimeout(r, 40));
  assert.deepEqual(states, []);

  // Tap-only mode activates on completed tap and ignores swipes.
  tapOnly = true;
  fire("pointerdown", 6, 40);
  assert.equal(taps, 0);
  fire("pointerup", 6, 42);
  assert.equal(taps, 1);
  fire("pointerdown", 7, 6);
  fire("pointermove", 7, 30);
  fire("pointerup", 7, 30);
  assert.equal(taps, 1);

  // Unmounting while a button is held releases it cleanly and removes all listeners.
  tapOnly = false;
  states.length = 0;
  fire("pointerdown", 8, 40);
  assert.deepEqual(states, [true]);
  detach();
  assert.deepEqual(states, [true, false]);
  assert.equal(dataset.pressed, undefined);
  assert.equal(listeners.size, 0);
});

test("suppressLongPress attaches a non-passive touchstart preventDefault handler", () => {
  let registeredType = "";
  let registeredPassive: boolean | undefined;
  let handler: ((event: Event) => void) | null = null;
  let removed = false;
  const fakeNode = {
    addEventListener(type: string, fn: (event: Event) => void, opts?: AddEventListenerOptions) {
      registeredType = type;
      handler = fn;
      registeredPassive = opts?.passive;
    },
    removeEventListener(type: string, fn: (event: Event) => void) {
      if (type === registeredType && fn === handler) removed = true;
    },
  } as unknown as Element;

  const cleanup = suppressLongPress(fakeNode);
  assert.equal(registeredType, "touchstart");
  assert.equal(registeredPassive, false);
  let prevented = false;
  handler!({ preventDefault() { prevented = true; } } as Event);
  assert.equal(prevented, true);
  cleanup();
  assert.equal(removed, true);
});
