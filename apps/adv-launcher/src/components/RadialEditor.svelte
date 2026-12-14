<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import GamepadKeyPicker from "./GamepadKeyPicker.svelte";
  import { bindingCanLatch, type KeyBinding, type PenShortcutKind } from "../lib/key-layouts";
  import { device } from "../lib/device.svelte";
  import {
    gameHasOwnRadial,
    penShortcuts,
    setPenShortcut,
    radialSlots,
    setGameOwnRadial,
    setRadialSlot,
    sharedRadialSlots,
  } from "../lib/key-layouts.svelte";
  import type { ButtonGlyph } from "../lib/gamepad";
  import { SLOT_COUNT } from "../lib/radial";

  /**
   * The pause menu's quick radial editor: the eight slots in a ring as the
   * radial draws them. A tap on a slot opens the key picker, which can also
   * empty it. Edits go to this game's own radial, made from the shared one
   * on its first edit, or to the shared one every other game uses.
   *
   * On iOS it also sets what Apple Pencil's double tap and squeeze do,
   * from the same keys plus the radial itself, for every game.
   */
  let {
    gameId,
    onpickingchange,
  }: {
    gameId: string;
    onpickingchange?: (picking: boolean) => void;
  } = $props();

  const ARROWS = ["↑", "↗", "→", "↘", "↓", "↙", "←", "↖"];
  const NAMES = ["上", "右上", "右", "右下", "下", "左下", "左", "左上"];

  // svelte-ignore state_referenced_locally
  let scope = $state<"game" | "global">(gameHasOwnRadial(gameId) ? "game" : "global");
  let picking = $state<number | null>(null);
  let penPicking = $state<PenShortcutKind | null>(null);
  const PEN_ROWS: { kind: PenShortcutKind; name: string; glyph: string }[] = [
    { kind: "tap", name: "双击", glyph: "2×" },
    { kind: "squeeze", name: "捏一下", glyph: "◖◗" },
  ];
  const pens = $derived(penShortcuts());

  const own = $derived(gameHasOwnRadial(gameId));
  const slots = $derived(scope === "game" ? radialSlots(gameId) : sharedRadialSlots());
  const target = $derived(scope === "game" ? gameId : null);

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
    setPenShortcut(penPicking, { binding, latch });
  }

  function penLatch(on: boolean) {
    const slot = penPicking && pens[penPicking];
    if (!penPicking || !slot) return;
    setPenShortcut(penPicking, { ...slot, latch: on && bindingCanLatch(slot.binding) });
  }

  function penClear() {
    if (!penPicking) return;
    setPenShortcut(penPicking, null);
    penPicking = null;
  }

  const offsets = Array.from({ length: SLOT_COUNT }, (_, i) => {
    const angle = (i * Math.PI) / 4;
    return { x: Math.sin(angle) * 84, y: -Math.cos(angle) * 84 };
  });
</script>

{#if penPicking !== null}
  {@const row = PEN_ROWS.find((r) => r.kind === penPicking)!}
  <GamepadKeyPicker
    inline
    glyph={{ glyph: row.glyph, name: `Apple Pencil · ${t(row.name)}`, shape: "round" }}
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
    allowRadial={false}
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
    <div class="scope-bar">
      <div class="seg" role="radiogroup" aria-label={t("作用域")}>
        <button type="button" role="radio" aria-checked={scope === "game"} class:on={scope === "game"} onclick={() => (scope = "game")}>
          {t("仅此游戏")}
        </button>
        <button type="button" role="radio" aria-checked={scope === "global"} class:on={scope === "global"} onclick={() => (scope = "global")}>
          {t("全局默认")}
        </button>
      </div>
      {#if scope === "game" && own}
        <button type="button" class="quiet" onclick={() => setGameOwnRadial(gameId, false)}>
          {t("恢复跟随全局")}
        </button>
      {/if}
    </div>

    <div class="ring" role="group" aria-label={t("快捷轮盘")}>
      {#each slots as slot, i (i)}
        <button
          type="button"
          class="slot"
          class:empty={!slot}
          style="--sx: {offsets[i]!.x}px; --sy: {offsets[i]!.y}px"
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

    {#if device.platform === "ios"}
      <div class="pen">
        <h3>Apple Pencil</h3>
        {#each PEN_ROWS as row (row.kind)}
          {@const slot = pens[row.kind]}
          <button type="button" class="pen-row" onclick={() => (penPicking = row.kind)}>
            <span>{t(row.name)}</span>
            <span class="value">{slot ? label(slot.binding) : t("无")}</span>
          </button>
        {/each}
        <p class="how">{t("所有游戏通用。在系统设置里关闭的手势不起作用。")}</p>
      </div>
    {/if}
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
    display: inline-flex;
    padding: 2px;
    border-radius: 9px;
    background: var(--field);
    gap: 2px;
    flex: none;
  }
  .seg button {
    all: unset;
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
    background: var(--pop);
    color: var(--fg);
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
    width: 232px;
    height: 232px;
    border-radius: 50%;
    background: var(--field);
    flex: none;
  }
  .slot {
    all: unset;
    box-sizing: border-box;
    position: absolute;
    left: 50%;
    top: 50%;
    min-width: 56px;
    height: 44px;
    padding: 0 8px;
    border-radius: 12px;
    background: var(--pop);
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.14);
    color: var(--fg);
    font-size: 13px;
    line-height: 1.1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    white-space: nowrap;
    cursor: pointer;
    transform: translate(-50%, -50%) translate(var(--sx), var(--sy));
    -webkit-tap-highlight-color: transparent;
  }
  .slot small {
    font-size: 10px;
    color: var(--fg3);
  }
  .slot.empty {
    min-width: 44px;
    background: transparent;
    box-shadow: inset 0 0 0 1px var(--line);
    color: var(--fg3);
  }
  .slot:active {
    background: var(--sel);
  }
  .hint {
    position: absolute;
    left: 50%;
    top: 50%;
    width: 96px;
    transform: translate(-50%, -50%);
    text-align: center;
    font-size: 12px;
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
</style>
