<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { call, onHostEvent } from "../lib/bridge";
  import { t } from "../lib/i18n.svelte";
  import { mouseButtonOf, type KeyBinding, type PenShortcutKind, type RadialSlot, type SubtitleAction } from "../lib/key-layouts";
  import { penShortcuts, radialSlots } from "../lib/key-layouts.svelte";
  import { nav } from "../lib/nav.svelte";
  import { modal, shown } from "../lib/overlay";
  import { isCtrl, lockCtrl, onCtrlUnlocked } from "../lib/ctrl-lock";
  import {
    BASE_DIAMETER,
    HUB_SHARE,
    LABEL_SHARE,
    PAD_DEAD_ZONE,
    pickSlot,
    polar,
    radialDiameter,
    SLOT_COUNT,
    TOUCH_DEAD_ZONE,
    wedgeAt,
    wedgePath,
  } from "../lib/radial";
  import type { GameLayout } from "../lib/screen.svelte";

  /**
   * The quick radial: eight shortcuts in a ring over the middle of the game.
   * The host summons and aims it (src-tauri/src/radial.rs): two resting
   * fingers or a letterbox hold on touch, a held button on a controller.
   * Letting go chooses the slot the aim points at, and the slot's key goes
   * to the game on that frame, not after the closing animation.
   *
   * Letting go without aiming keeps it open: a tap on a slot, or a flick
   * in its direction anywhere, chooses; a tap elsewhere or a second finger
   * dismisses it. A pen opens it just above its tip, kept on screen, and
   * taps a slot; hovering lights the slot under it. Apple Pencil's double
   * tap and squeeze, and a Bluetooth S Pen's air actions, run their own
   * shortcut, which may be this radial. While paused, only a shortcut bound
   * to the menu works, closing it, as a controller's menu button does. Slots
   * marked to lock
   * press their key until chosen again
   * or until the pause menu opens; a locked Ctrl also lets go at the next
   * touch on the game (lib/ctrl-lock.ts).
   *
   * Only transform and opacity animate, so the compositor runs it even when
   * the page is busy, and nothing is drawn once it has closed.
   */
  interface Props {
    gameId: string;
    layout: GameLayout | null;
    /** Something else holds the game's input: the radial does not open. */
    blocked: boolean;
    /** The game is paused: locked keys let go. */
    paused: boolean;
    onmenu: () => void;
    /** Opens or closes the pause menu. */
    ontogglemenu: () => void;
    onkeyboard: () => void;
    onhide: () => void;
    /** Saves a screenshot of the game. */
    onscreenshot: () => void;
    onsubtitle: (action: SubtitleAction) => void;
  }
  let { gameId, layout, blocked, paused, onmenu, ontogglemenu, onkeyboard, onhide, onscreenshot, onsubtitle }: Props = $props();

  interface RadialEvent {
    phase: "open" | "aim" | "release" | "cancel";
    source: "touch" | "pad" | "pen";
    x: number;
    y: number;
  }

  interface PenShortcutEvent {
    kind: PenShortcutKind;
    /** The Pencil hovers at `x`, `y`, in points from the frame's top-left. */
    hover: boolean;
    x: number;
    y: number;
  }

  /** How long a chosen key stays down, as a tap holds its button (AND-APP-14). */
  const CLICK_MS = 100;
  /** How long the chosen slot stays after the others fade. */
  const CHOSEN_MS = 80;
  const CLOSE_MS = 80;

  type Phase = "closed" | "aiming" | "sticky" | "chosen" | "closing";
  let phase = $state<Phase>("closed");
  let selected = $state<number | null>(null);
  let locks = $state<Record<string, true>>({});
  /** True while a transition runs, for will-change. */
  let animating = $state(false);
  let source: RadialEvent["source"] = "touch";
  /** Where a pen opened the radial, in points from the frame's top-left. */
  let anchor = $state<{ x: number; y: number } | null>(null);
  /** The aim left the dead zone since the radial opened. */
  let travelled = false;
  let ignoring = false;
  /** How long the current close fades. */
  let closeMs = $state(CLOSE_MS);
  let timer: ReturnType<typeof setTimeout> | undefined;

  let vw = $state(typeof window !== "undefined" ? window.innerWidth : 844);
  let vh = $state(typeof window !== "undefined" ? window.innerHeight : 390);

  const slots = $derived(radialSlots(gameId));
  const filled = $derived(slots.map((slot) => slot !== null));
  const game = $derived(layout?.game ?? { x: 0, y: 0, width: vw, height: vh });
  const diameter = $derived(radialDiameter(game.height, layout?.height ?? vh));
  const k = $derived(diameter / BASE_DIAMETER);
  /** The pen's tip on screen, which the radial grows from. */
  const tip = $derived(anchor && { x: game.x + anchor.x, y: game.y + anchor.y });
  /**
   * The middle of the game, or half a radius above a pen's tip, since the
   * hand holding it is always below; moved whole onto the screen at an edge.
   */
  const center = $derived.by(() => {
    if (!tip) return { x: game.x + game.width / 2, y: game.y + game.height / 2 };
    const r = diameter / 2;
    const clamp = (v: number, size: number) => Math.min(Math.max(v, r), Math.max(r, size - r));
    return { x: clamp(tip.x, vw), y: clamp(tip.y - r / 2, vh) };
  });
  const origin = $derived(
    tip ? `${tip.x - center.x + diameter / 2}px ${tip.y - center.y + diameter / 2}px` : "50% 50%",
  );
  /** The wedges in the ring's own units: radius 100 around the origin. */
  const WEDGES = Array.from({ length: SLOT_COUNT }, (_, i) => wedgePath(i, 100, 100 * HUB_SHARE));
  /** Label centres, as a share of the ring's box. */
  const LABELS = Array.from({ length: SLOT_COUNT }, (_, i) => polar(LABEL_SHARE * 50, i * 45));
  /** How far a chosen wedge moves out, in the ring's units. */
  const POP = Array.from({ length: SLOT_COUNT }, (_, i) => polar(4, i * 45));
  const visible = $derived(phase !== "closed");
  const open = $derived(phase === "aiming" || phase === "sticky");

  function lockKey(binding: KeyBinding): string {
    return binding.kind === "mouse" ? `mouse:${mouseButtonOf(binding)}` : binding.kind === "vk" ? `vk:${binding.vk}` : "";
  }

  function label(binding: KeyBinding): string {
    if (binding.kind === "sys" || binding.kind === "mouse" || binding.kind === "wheel" || binding.label === "退格") {
      return t(binding.label);
    }
    return binding.label;
  }

  /** The chosen slot's key, and for a locking slot what choosing it does. */
  const centerText = $derived.by(() => {
    const slot = selected === null ? null : slots[selected];
    if (!slot) return { name: "", note: "" };
    const note = !slot.latch ? "" : locks[lockKey(slot.binding)] ? t("解除锁定") : t("锁定此键");
    return { name: label(slot.binding), note };
  });

  /** A light tick as the choice moves: the pen's own haptic for a pen. */
  function haptic() {
    if (source === "pen") void call("pen_feedback", { completed: false }, null).catch(() => {});
    else void call("haptic_tick", {}, null).catch(() => {});
  }

  function edge(binding: KeyBinding, down: boolean) {
    if (binding.kind === "vk") {
      void call("game_key", { key: binding.vk, down }, null).catch(() => {});
    } else if (binding.kind === "mouse") {
      const btn = mouseButtonOf(binding);
      const button = btn === "middle" ? 2 : btn === "right" ? 1 : 0;
      void call("game_mouse_button", { right: btn === "right", button, down }, null).catch(() => {});
    }
  }

  function run(slot: RadialSlot) {
    const b = slot.binding;
    if (b.kind === "wheel") {
      void call("game_wheel", { notches: b.notches }, null).catch(() => {});
    } else if (b.kind === "sys") {
      if (b.sys === "menu") onmenu();
      else if (b.sys === "kbd") onkeyboard();
      else if (b.sys === "hide") onhide();
      else if (b.sys === "shot") onscreenshot();
      else if (b.sys === "subtitle-hide" || b.sys === "subtitle-history" || b.sys === "subtitle-translate") onsubtitle(b.sys);
    } else if (slot.latch) {
      const key = lockKey(b);
      const locked = Boolean(locks[key]);
      // A locked Ctrl lets go at the next touch (ctrl-lock.ts).
      if (isCtrl(b)) lockCtrl(!locked);
      else edge(b, !locked);
      if (locked) delete locks[key];
      else locks[key] = true;
    } else {
      edge(b, true);
      setTimeout(() => edge(b, false), CLICK_MS);
    }
  }

  function releaseLocks() {
    for (const key of Object.keys(locks)) {
      const [kind, value] = key.split(":");
      const binding: KeyBinding =
        kind === "vk"
          ? { kind: "vk", vk: Number(value), label: "" }
          : { kind: "mouse", button: value as "left" | "middle" | "right", label: "" };
      if (isCtrl(binding)) lockCtrl(false);
      else edge(binding, false);
    }
    locks = {};
  }

  function settle(next: Phase, after: number, then: () => void) {
    clearTimeout(timer);
    phase = next;
    animating = true;
    timer = setTimeout(then, after);
  }

  function choose(index: number) {
    const slot = slots[index];
    if (!slot) return close();
    selected = index;
    // The key goes now; the ring only fades after it.
    if (source === "pen") void call("pen_feedback", { completed: true }, null).catch(() => {});
    run(slot);
    closeMs = CLOSE_MS / 2;
    settle("chosen", CHOSEN_MS, () => settle("closing", closeMs, finish));
  }

  function close() {
    if (phase === "closed" || phase === "closing") return;
    stickyPointer = null;
    closeMs = CLOSE_MS;
    settle("closing", closeMs, finish);
  }

  function finish() {
    clearTimeout(timer);
    animating = false;
    phase = "closed";
    selected = null;
    // The pen's side button dismisses an open radial; this one is gone.
    if (anchor) void call("game_radial_closed", {}, null).catch(() => {});
    anchor = null;
  }

  function aim(x: number, y: number) {
    const deadZone = source === "pad" ? PAD_DEAD_ZONE : TOUCH_DEAD_ZONE;
    if (Math.hypot(x, y) >= deadZone) travelled = true;
    const next = pickSlot(x, y, filled, deadZone, selected);
    if (next === selected) return;
    selected = next;
    if (next === null) return;
    if (source === "touch") haptic();
    else void call("gamepad_radial_tick", {}, null).catch(() => {});
  }

  function onRadial(event: RadialEvent) {
    switch (event.phase) {
      case "open":
        ignoring = blocked;
        if (ignoring) return;
        clearTimeout(timer);
        source = event.source;
        travelled = false;
        selected = null;
        stickyPointer = null;
        // A pen never aims: the ring waits for its tip.
        anchor = source === "pen" ? { x: event.x, y: event.y } : null;
        phase = source === "pen" ? "sticky" : "aiming";
        animating = true;
        return;
      case "aim":
        if (!ignoring && phase === "aiming") aim(event.x, event.y);
        return;
      case "release":
        if (ignoring || phase !== "aiming") return;
        if (selected !== null) choose(selected);
        else if (source === "touch" && !travelled) phase = "sticky";
        else close();
        return;
      case "cancel":
        if (!ignoring) close();
    }
  }

  /**
   * A pen shortcut: Apple Pencil's double tap or squeeze, for which the
   * host moved the mouse under a hovering Pencil, or an S Pen air action.
   */
  function onPenShortcut(event: PenShortcutEvent) {
    const slot = penShortcuts(gameId)[event.kind];
    if (!slot) return;
    const menu = slot.binding.kind === "sys" && slot.binding.sys === "menu";
    if (paused) {
      if (menu) ontogglemenu();
      return;
    }
    if (blocked) return;
    if (slot.binding.kind !== "sys" || slot.binding.sys !== "radial") return run(slot);
    // Again with the pen's radial open: it closes.
    if (phase === "sticky" && source === "pen") return close();
    onRadial({ phase: "open", source: "pen", x: event.x, y: event.y });
    if (!event.hover) anchor = null;
  }

  // A finger in the open radial: a tap on a slot or a flick chooses.
  let stickyPointer: { id: number; x: number; y: number; slot: number | null; flicked: boolean } | null = null;

  /** The filled slot whose wedge is under a point. */
  function slotAt(x: number, y: number): number | null {
    return wedgeAt(x - center.x, y - center.y, diameter / 2, filled);
  }

  function stickyDown(event: PointerEvent) {
    event.preventDefault();
    if (stickyPointer) return close();
    const slot = slotAt(event.clientX, event.clientY);
    stickyPointer = { id: event.pointerId, x: event.clientX, y: event.clientY, slot, flicked: false };
    if (slot !== null && slot !== selected) {
      selected = slot;
      haptic();
    }
  }

  function stickyMove(event: PointerEvent) {
    const start = stickyPointer;
    if (!start && event.pointerType === "pen") {
      // A hovering pen lights the slot under it.
      selected = slotAt(event.clientX, event.clientY);
      return;
    }
    if (!start || event.pointerId !== start.id) return;
    const dx = event.clientX - start.x;
    const dy = event.clientY - start.y;
    if (Math.hypot(dx, dy) < TOUCH_DEAD_ZONE) return;
    start.flicked = true;
    const next = pickSlot(dx, dy, filled, TOUCH_DEAD_ZONE, selected);
    if (next !== selected) {
      selected = next;
      if (next !== null) haptic();
    }
  }

  function stickyUp(event: PointerEvent) {
    const start = stickyPointer;
    if (!start || event.pointerId !== start.id) return;
    stickyPointer = null;
    const pick = start.flicked ? selected : start.slot;
    if (pick !== null && slots[pick]) choose(pick);
    else close();
  }

  $effect(() => {
    if (blocked) untrack(close);
  });
  $effect(() => {
    if (paused) untrack(releaseLocks);
  });
  $effect(() => {
    if (phase !== "sticky") return;
    return nav.onBack(() => {
      close();
      return true;
    });
  });
  // A rotation or a new layout moves the game under the radial.
  $effect(() => {
    void layout?.width;
    void layout?.height;
    untrack(close);
  });

  onMount(() => {
    const stop = onHostEvent<RadialEvent>("radial", onRadial);
    const stopPen = onHostEvent<PenShortcutEvent>("pen_shortcut", onPenShortcut);
    const stopUnlocked = onCtrlUnlocked(() => delete locks["vk:17"]);
    return () => {
      stop();
      stopPen();
      stopUnlocked();
      clearTimeout(timer);
      releaseLocks();
    };
  });
</script>

<svelte:window
  onresize={() => {
    vw = window.innerWidth;
    vh = window.innerHeight;
  }}
/>

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div
  class="catcher"
  class:on={phase === "sticky"}
  onpointerdown={stickyDown}
  onpointermove={stickyMove}
  onpointerup={stickyUp}
  onpointercancel={close}
  {@attach phase === "sticky" && modal}
></div>
<div
  class="radial"
  class:open
  class:chosen={phase === "chosen"}
  class:closing={phase === "closing"}
  class:animating
  style="--x: {center.x - diameter / 2}px; --y: {center.y - diameter / 2}px; --d: {diameter}px; --k: {k}; --close: {closeMs}ms; transform-origin: {origin}"
  aria-hidden={!visible}
  ontransitionend={(event) => {
    if (event.target === event.currentTarget) animating = false;
  }}
  {@attach visible && shown}
>
  <svg class="ring" viewBox="-104 -104 208 208" aria-hidden="true">
    {#each slots as slot, i (i)}
      <path
        class="wedge"
        class:empty={!slot}
        class:sel={selected === i && slot !== null}
        style="--px: {POP[i]!.x}px; --py: {POP[i]!.y}px"
        d={WEDGES[i]}
      />
    {/each}
    <circle class="hub" r={100 * HUB_SHARE - 2.5} />
  </svg>
  {#each slots as slot, i (i)}
    {#if slot}
      <div
        class="label"
        class:sel={selected === i}
        style="left: {50 + LABELS[i]!.x}%; top: {50 + LABELS[i]!.y}%; --px: {POP[i]!.x}; --py: {POP[i]!.y}"
      >
        <span>{label(slot.binding)}</span>
        {#if slot.latch && locks[lockKey(slot.binding)]}
          <svg class="lock" viewBox="0 0 12 12" aria-label={t("锁定中")}>
            <rect x="2.5" y="5.5" width="7" height="5" rx="1" fill="currentColor" />
            <path d="M4 5.5V4a2 2 0 0 1 4 0v1.5" fill="none" stroke="currentColor" stroke-width="1.2" />
          </svg>
        {/if}
      </div>
    {/if}
  {/each}
  <div class="center">
    <span>{centerText.name}</span>
    {#if centerText.note}<small>{centerText.note}</small>{/if}
  </div>
</div>

<style>
  .catcher {
    position: fixed;
    inset: 0;
    pointer-events: none;
    touch-action: none;
  }
  .catcher.on {
    pointer-events: auto;
  }
  .radial {
    position: fixed;
    left: 0;
    top: 0;
    width: var(--d);
    height: var(--d);
    pointer-events: none;
    visibility: hidden;
    opacity: 0;
    transform: translate3d(var(--x), var(--y), 0) scale(0.9);
    color: #ececea;
    z-index: 30;
  }
  .radial.open,
  .radial.chosen {
    visibility: visible;
    opacity: 1;
    transform: translate3d(var(--x), var(--y), 0) scale(1);
    transition:
      opacity 120ms cubic-bezier(0.2, 0.9, 0.3, 1),
      transform 120ms cubic-bezier(0.2, 0.9, 0.3, 1);
  }
  .radial.closing {
    visibility: visible;
    opacity: 0;
    transform: translate3d(var(--x), var(--y), 0) scale(0.95);
    transition:
      opacity var(--close) ease-out,
      transform var(--close) ease-out;
  }
  .radial.animating {
    will-change: transform, opacity;
  }
  .ring {
    position: absolute;
    inset: calc(-4px * var(--k));
    width: calc(100% + 8px * var(--k));
    height: calc(100% + 8px * var(--k));
    overflow: visible;
    filter: drop-shadow(0 8px 24px rgba(0, 0, 0, 0.3));
  }
  .wedge {
    fill: rgba(28, 28, 31, 0.84);
    transition:
      fill 60ms ease-out,
      transform 60ms ease-out,
      opacity 80ms ease-out;
  }
  .wedge.empty {
    fill: rgba(28, 28, 31, 0.42);
  }
  .wedge.sel {
    fill: #f4f4f1;
    transform: translate(var(--px), var(--py));
  }
  .hub {
    fill: rgba(20, 20, 22, 0.9);
    transition: opacity 80ms ease-out;
  }
  .label {
    position: absolute;
    display: flex;
    align-items: center;
    gap: calc(3px * var(--k));
    transform: translate(-50%, -50%);
    font-size: calc(12.5px * var(--k));
    font-weight: 500;
    /* A wedge is about 60 points wide here: longer labels take a second line. */
    max-width: calc(70px * var(--k));
    width: max-content;
    line-height: 1.15;
    text-align: center;
    text-wrap: balance;
    transition:
      transform 60ms ease-out,
      color 60ms ease-out,
      opacity 80ms ease-out;
  }
  .label.sel {
    color: #141416;
    font-weight: 600;
    /* Moves out with its wedge: the ring's units are about a point each. */
    transform: translate(-50%, -50%) translate(calc(var(--px) * var(--k) * 1px), calc(var(--py) * var(--k) * 1px));
  }
  .center {
    position: absolute;
    left: 50%;
    top: 50%;
    width: calc(64px * var(--k));
    transform: translate(-50%, -50%);
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: calc(2px * var(--k));
    text-align: center;
    font-size: calc(14px * var(--k));
    font-weight: 600;
    line-height: 1.15;
    overflow-wrap: anywhere;
    transition: opacity 80ms ease-out;
  }
  .center small {
    font-size: calc(10px * var(--k));
    font-weight: 500;
    color: #a9a9a5;
  }
  /* Chosen: the other slots fade first, the chosen one stays a moment. */
  .radial.chosen .hub,
  .radial.chosen .center,
  .radial.chosen .wedge:not(.sel),
  .radial.chosen .label:not(.sel) {
    opacity: 0;
  }
  @media (prefers-reduced-motion: reduce) {
    .radial,
    .radial.open,
    .radial.chosen,
    .radial.closing {
      transform: translate3d(var(--x), var(--y), 0);
    }
    .radial.open,
    .radial.chosen {
      transition: opacity 80ms linear;
    }
    .radial.closing {
      transition: opacity var(--close) linear;
    }
    .wedge,
    .wedge.sel {
      transition: opacity 80ms linear;
      transform: none;
    }
    .label,
    .label.sel {
      transition: opacity 80ms linear;
      transform: translate(-50%, -50%);
    }
  }
</style>
