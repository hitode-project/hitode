<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import GamepadKeyPicker from "./GamepadKeyPicker.svelte";
  import { bindingCanLatch, type KeyBinding, type PenShortcutKind } from "../lib/key-layouts";
  import { device } from "../lib/device.svelte";
  import { segGlide } from "../lib/seg-glide";
  import {
    followSharedShortcuts,
    gameHasOwnShortcuts,
    penShortcuts,
    setPenShortcut,
    radialSlots,
    setRadialSlot,
    sharedRadialSlots,
  } from "../lib/key-layouts.svelte";
  import type { ButtonGlyph } from "../lib/gamepad";
  import { HUB_SHARE, LABEL_SHARE, polar, SLOT_COUNT, wedgePath } from "../lib/radial";

  /**
   * The pause menu's quick radial editor: the eight slots in a ring as the
   * radial draws them. A tap on a slot opens the key picker, which can also
   * empty it. Edits go to this game's own radial, made from the shared one
   * on its first edit, or to the shared one every other game uses.
   *
   * Below it are the pen shortcuts this device has: Apple Pencil's double
   * tap and squeeze on iOS, a Bluetooth S Pen's air actions on a Samsung.
   * They pick from the same keys plus the radial itself, in the same scope.
   * Settings shows it without a game, for the shared radial and shortcuts.
   */
  let {
    gameId,
    onpickingchange,
  }: {
    /** The running game; Settings leaves it out and edits only the shared set. */
    gameId?: string;
    onpickingchange?: (picking: boolean) => void;
  } = $props();

  const ARROWS = ["↑", "↗", "→", "↘", "↓", "↙", "←", "↖"];
  const NAMES = ["上", "右上", "右", "右下", "下", "左下", "左", "左上"];

  // svelte-ignore state_referenced_locally
  let scope = $state<"game" | "global">(gameId && gameHasOwnShortcuts(gameId) ? "game" : "global");
  let picking = $state<number | null>(null);
  let penPicking = $state<PenShortcutKind | null>(null);
  interface PenRow {
    kind: PenShortcutKind;
    name: string;
    glyph: string;
  }
  const PENCIL_ROWS: PenRow[] = [
    { kind: "tap", name: "双击", glyph: "2×" },
    { kind: "squeeze", name: "捏一下", glyph: "◖◗" },
  ];
  const AIR_ROWS: PenRow[] = [
    { kind: "air-click", name: "单击", glyph: "1×" },
    { kind: "air-double", name: "双击", glyph: "2×" },
    { kind: "air-up", name: "上挥", glyph: "↑" },
    { kind: "air-down", name: "下挥", glyph: "↓" },
    { kind: "air-left", name: "左挥", glyph: "←" },
    { kind: "air-right", name: "右挥", glyph: "→" },
    { kind: "air-cw", name: "顺时针画圈", glyph: "↻" },
    { kind: "air-ccw", name: "逆时针画圈", glyph: "↺" },
  ];
  const penGroups = $derived(
    [
      device.pencilShortcuts && { title: "Apple Pencil", rows: PENCIL_ROWS, note: "在系统设置里关闭的手势不起作用。" },
      device.penAirActions && {
        title: "S Pen 隔空操作",
        rows: AIR_ROWS,
        note: "S Pen 有隔空操作时可用。首次使用请在 设置 › 高级功能 › S Pen › 隔空操作 › 应用操作 中打开 Hitode。",
      },
    ].filter((group) => group !== false),
  );
  const pens = $derived(penShortcuts(scope === "game" && gameId ? gameId : null));
  const penRow = $derived([...PENCIL_ROWS, ...AIR_ROWS].find((row) => row.kind === penPicking));

  const own = $derived(gameId ? gameHasOwnShortcuts(gameId) : false);
  const slots = $derived(scope === "game" && gameId ? radialSlots(gameId) : sharedRadialSlots());
  const target = $derived(scope === "game" && gameId ? gameId : null);

  $effect(() => {
    onpickingchange?.(picking !== null || penPicking !== null);
  });

  function glyph(index: number): ButtonGlyph {
    return { glyph: ARROWS[index]!, name: t("{0} 方位", t(NAMES[index]!)), shape: "round" };
  }

  function label(binding: KeyBinding): string {
    if (binding.kind === "sys" || binding.kind === "mouse" || binding.kind === "wheel" || binding.label === "退格") {
      return t(binding.label);
    }
    return binding.label;
  }

  function pick(binding: KeyBinding) {
    if (picking === null) return;
    const latch = Boolean(slots[picking]?.latch) && bindingCanLatch(binding);
    setRadialSlot(target, picking, { binding, latch });
  }

  function latch(on: boolean) {
    const slot = picking === null ? null : slots[picking];
    if (picking === null || !slot) return;
    setRadialSlot(target, picking, { ...slot, latch: on && bindingCanLatch(slot.binding) });
  }

  function clear() {
    if (picking === null) return;
    setRadialSlot(target, picking, null);
    picking = null;
  }

  function penPick(binding: KeyBinding) {
    if (!penPicking) return;
    const latch = Boolean(pens[penPicking]?.latch) && bindingCanLatch(binding);
    setPenShortcut(target, penPicking, { binding, latch });
  }

  function penLatch(on: boolean) {
    const slot = penPicking && pens[penPicking];
    if (!penPicking || !slot) return;
    setPenShortcut(target, penPicking, { ...slot, latch: on && bindingCanLatch(slot.binding) });
  }

  function penClear() {
    if (!penPicking) return;
    setPenShortcut(target, penPicking, null);
    penPicking = null;
  }

  /** The wedges as the radial draws them, in units of a radius-100 ring. */
  const WEDGES = Array.from({ length: SLOT_COUNT }, (_, i) => wedgePath(i, 100, 100 * HUB_SHARE));
  /** Label centres, as a share of the ring's box. */
  const LABELS = Array.from({ length: SLOT_COUNT }, (_, i) => polar(LABEL_SHARE * 50, i * 45));
</script>

{#if penPicking !== null && penRow}
  <GamepadKeyPicker
    inline
    actions="pen"
    glyph={{ glyph: penRow.glyph, name: t(penRow.name), shape: "round" }}
    entry={pens[penPicking] ?? undefined}
    backLabel="快捷轮盘"
    onpick={penPick}
    onlatch={penLatch}
    onclear={penClear}
    onclose={() => (penPicking = null)}
  />
{:else if picking !== null}
  <GamepadKeyPicker
    inline
    actions="radial"
    glyph={glyph(picking)}
    entry={slots[picking] ?? undefined}
    backLabel="快捷轮盘"
    onpick={pick}
    onlatch={latch}
    onclear={clear}
    onclose={() => (picking = null)}
  />
{:else}
  <div class="radial-editor">
    {#if gameId}
    <div class="scope-bar">
      <div class="seg" {@attach segGlide} role="radiogroup" aria-label={t("作用域")}>
        <button type="button" role="radio" aria-checked={scope === "game"} class:on={scope === "game"} onclick={() => (scope = "game")}>
          {t("仅此游戏")}
        </button>
        <button type="button" role="radio" aria-checked={scope === "global"} class:on={scope === "global"} onclick={() => (scope = "global")}>
          {t("全局默认")}
        </button>
      </div>
      {#if scope === "game" && own}
        <button type="button" class="quiet" onclick={() => followSharedShortcuts(gameId)}>
          {t("恢复跟随全局")}
        </button>
      {/if}
    </div>
    {/if}

    <div class="ring" role="group" aria-label={t("快捷轮盘")}>
      <!-- The wedges answer taps too; the buttons carry the labels and focus. -->
      <svg viewBox="-102 -102 204 204" aria-hidden="true">
        <circle class="base" r="102" />
        {#each slots as slot, i (i)}
          <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_static_element_interactions -->
          <path class="wedge" class:empty={!slot} d={WEDGES[i]} onclick={() => (picking = i)} />
        {/each}
      </svg>
      {#each slots as slot, i (i)}
        <button
          type="button"
          class="slot"
          class:empty={!slot}
          style="left: {50 + LABELS[i]!.x}%; top: {50 + LABELS[i]!.y}%"
          aria-label={`${t(NAMES[i]!)}: ${slot ? label(slot.binding) : t("空")}`}
          onclick={() => (picking = i)}
        >
          {#if slot}
            <span>{label(slot.binding)}</span>
            {#if slot.latch}<small>{t("切换")}</small>{/if}
          {:else}
            <span class="arrow" aria-hidden="true">{ARROWS[i]}</span>
          {/if}
        </button>
      {/each}
      <div class="hint">{t("点按方位设置")}</div>
    </div>
    <p class="how">{t("双指按住画面，或在黑边长按，呼出快捷轮盘；手柄可把一个按键设为快捷轮盘")}</p>

    {#each penGroups as group (group.title)}
      <div class="pen">
        <h3>{t(group.title)}</h3>
        {#each group.rows as row (row.kind)}
          {@const slot = pens[row.kind]}
          <button type="button" class="pen-row" onclick={() => (penPicking = row.kind)}>
            <span>{t(row.name)}</span>
            <span class="value">{slot ? label(slot.binding) : t("无")}</span>
          </button>
        {/each}
        <p class="how">{t(group.note)}</p>
      </div>
    {/each}
  </div>
{/if}

<style>
  .radial-editor {
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .scope-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    flex-wrap: wrap;
  }
  .seg {
    isolation: isolate;
    display: inline-flex;
    padding: 2px;
    border-radius: 9px;
    background: var(--field);
    gap: 2px;
    flex: none;
  }
  .seg button {
    all: unset;
    position: relative;
    transition: color var(--motion-base) ease;
    box-sizing: border-box;
    height: 28px;
    padding: 0 10px;
    border-radius: 7px;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg2);
    cursor: pointer;
    white-space: nowrap;
  }
  .seg button.on {
    color: var(--fg);
  }
  .seg button.on::before {
    content: "";
    position: absolute;
    inset: 0;
    z-index: -1;
    border-radius: inherit;
    background: var(--pop);
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.14);
  }
  :global(:root[data-touch]) .seg button {
    height: 34px;
    padding: 0 11px;
    font-size: 13px;
  }
  .ring {
    position: relative;
    align-self: center;
    /* Fits under the header on a landscape phone. */
    width: 240px;
    height: 240px;
    flex: none;
  }
  .ring svg {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    overflow: visible;
  }
  .base {
    fill: var(--field);
  }
  .wedge {
    fill: var(--pop);
    filter: drop-shadow(0 0.5px 1px rgba(0, 0, 0, 0.12));
    cursor: pointer;
    -webkit-tap-highlight-color: transparent;
  }
  .wedge.empty {
    fill: transparent;
    filter: none;
  }
  .wedge:active {
    fill: var(--sel);
  }
  .slot {
    all: unset;
    box-sizing: border-box;
    position: absolute;
    min-width: 48px;
    min-height: 40px;
    padding: 0 4px;
    border-radius: 10px;
    color: var(--fg);
    font-size: 13px;
    font-weight: 500;
    line-height: 1.1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    /* As in the radial: a wedge is about 66 points wide here. */
    width: max-content;
    max-width: 82px;
    line-height: 1.15;
    text-align: center;
    text-wrap: balance;
    cursor: pointer;
    transform: translate(-50%, -50%);
    -webkit-tap-highlight-color: transparent;
  }
  .slot small {
    font-size: 10px;
    color: var(--fg3);
  }
  .slot.empty {
    color: var(--fg3);
  }
  .slot:focus-visible {
    outline: 2px solid var(--accent);
  }
  .hint {
    position: absolute;
    left: 50%;
    top: 50%;
    width: 72px;
    transform: translate(-50%, -50%);
    text-align: center;
    font-size: 11px;
    pointer-events: none;
    color: var(--fg3);
  }
  .pen {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .pen h3 {
    margin: 0 2px;
    font-size: 12px;
    font-weight: 600;
    color: var(--fg2);
  }
  .pen-row {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    justify-content: space-between;
    min-height: 44px;
    padding: 0 12px;
    border-radius: 10px;
    background: var(--field);
    font-size: 13px;
    color: var(--fg);
    cursor: pointer;
  }
  .pen-row .value {
    color: var(--fg2);
  }
  .how {
    margin: 0;
    font-size: 12px;
    line-height: 1.5;
    color: var(--fg3);
    text-align: center;
  }
  button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .pen-row:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }
</style>
