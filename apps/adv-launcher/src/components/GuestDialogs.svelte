<script lang="ts" module>
  /** A guest window a dialog event names, echoed back as received. */
  export type DialogTarget = { dialog: number; hwnd: number; parent: number; id: number; createdUs: number };
  export type DialogControl = {
    target: DialogTarget;
    kind:
      | "push" | "check" | "radio" | "group" | "frame" | "label" | "edit" | "text" | "combo" | "list" | "track"
      | "progress" | "image" | "container" | "unavailable";
    text: string;
    x: number;
    y: number;
    width: number;
    height: number;
    enabled: boolean;
    check: number;
    items: string[];
    selection: number;
    range: [number, number] | null;
    value: number;
    /** A static's text alignment: 0 left, 1 center, 2 right. */
    align: 0 | 1 | 2;
    /** The control's own em size in guest pixels, when it sets a font. */
    fontSize: number | null;
    /** A picture's pixels as a `data:` URL. */
    image: string | null;
  };
  /** A visible guest dialog, in its client pixels (mobile_view.rs `game_dialogs`). */
  export type GuestDialog = {
    target: DialogTarget;
    text: string;
    x: number;
    y: number;
    width: number;
    height: number;
    enabled: boolean;
    modal: boolean;
    movable: boolean;
    focus: number;
    /** The dialog font's em size in guest pixels. */
    fontSize: number;
    bold: boolean;
    controls: DialogControl[];
  };
  export type GuestDialogSet = { active: number; blocksGame: boolean; dialogs: GuestDialog[] };
</script>

<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { call } from "../lib/bridge";
  import { modal, region } from "../lib/overlay";

  /**
   * The game's own dialogs (MessageBox and resource dialogs) on mobile, which
   * has no native projection. The guest owns every state: a click only
   * reports the press, and the next `game_dialogs` shows the result.
   */
  let { set }: { set: GuestDialogSet } = $props();

  let width = $state(window.innerWidth);
  let height = $state(window.innerHeight);
  let layer: HTMLDivElement | undefined = $state();
  type GuestFrame = Pick<GuestDialog, "x" | "y" | "width" | "height">;
  let anchor: GuestFrame | undefined = $state.raw();
  $effect.pre(() => {
    const first = set.dialogs[0];
    if (!anchor && first) {
      const { x, y, width, height } = first;
      anchor = { x, y, width, height };
    }
  });

  const active = $derived(set.dialogs.find((d) => d.enabled && d.target.hwnd === set.active));
  $effect(() => {
    if (!active) {
      if (layer?.contains(document.activeElement)) (document.activeElement as HTMLElement).blur();
      return;
    }
    const panel = layer?.querySelector<HTMLElement>(`[data-dialog="${active.target.hwnd}"]`);
    const control = panel?.querySelector<HTMLElement>(`[data-control="${active.focus}"]`);
    if (control?.contains(document.activeElement)) return;
    (control ?? panel)?.focus({ preventScroll: true });
  });

  // Keep the elements mounted in the same order when Wine changes their z-order.
  const panels = $derived(set.dialogs.map((dialog, z) => ({ dialog, z }))
    .sort((a, b) => a.dialog.target.hwnd - b.dialog.target.hwnd));

  /** Guest pixels are sized for a mouse; enlarge them for fingers when they fit. */
  function scale(dialog: GuestFrame) {
    const fit = Math.min((width - 32) / Math.max(1, dialog.width), (height - 96) / Math.max(1, dialog.height));
    return Math.max(0.5, Math.min(1.6, fit));
  }

  type Input =
    | { kind: "activate" | "focus"; target: DialogTarget }
    | { kind: "move"; target: DialogTarget; x: number; y: number }
    | { kind: "key"; target: DialogTarget; key: number; shift: boolean }
    | { kind: "click"; target: DialogTarget }
    | { kind: "select"; target: DialogTarget; index: number }
    | { kind: "track"; target: DialogTarget; value: number }
    | { kind: "text"; target: DialogTarget; text: string };
  function send(input: Input) {
    void call("game_dialog", { input }, null).catch((error) => console.error("game_dialog failed", error));
  }

  function activate(event: PointerEvent, dialog: GuestDialog) {
    if (!dialog.enabled) event.preventDefault();
    else if (dialog.target.hwnd !== set.active) send({ kind: "activate", target: dialog.target });
  }

  function focusControl(event: FocusEvent, dialog: GuestDialog) {
    const handle = (event.target as HTMLElement).closest<HTMLElement>("[data-control]")?.dataset.control;
    const control = dialog.controls.find((c) => c.target.hwnd === Number(handle) && c.enabled);
    if (dialog.enabled && control && control.target.hwnd !== dialog.focus) send({ kind: "focus", target: control.target });
  }

  function key(event: KeyboardEvent, dialog: GuestDialog) {
    if (!dialog.enabled || event.isComposing || event.defaultPrevented) return;
    const keys: Record<string, number> = { Tab: 9, Enter: 13, Escape: 27 };
    const code = keys[event.key];
    if (!code || (code !== 9 && event.target instanceof HTMLSelectElement)) return;
    event.preventDefault();
    send({ kind: "key", target: dialog.target, key: code, shift: event.shiftKey });
  }

  function center(dialog: GuestDialog) {
    const reference = anchor ?? dialog;
    const s = scale(reference);
    return {
      x: width / 2 + (dialog.x + dialog.width / 2 - reference.x - reference.width / 2) * s,
      y: height / 2 + (dialog.y + dialog.height / 2 - reference.y - reference.height / 2) * s,
    };
  }

  function fit(value: number, extent: number, viewport: number) {
    return Math.min(Math.max(0, value), Math.max(0, viewport - extent));
  }

  type Drag = {
    pointer: number; dialog: GuestDialog; startX: number; startY: number;
    left: number; top: number; width: number; height: number; x: number; y: number;
  };
  let drag = $state<Drag>();

  function startDrag(event: PointerEvent, dialog: GuestDialog) {
    if (!dialog.enabled || !dialog.movable || drag || event.button !== 0) return;
    const frame = (event.currentTarget as HTMLElement).parentElement!.getBoundingClientRect();
    layer!.setPointerCapture(event.pointerId);
    drag = {
      pointer: event.pointerId, dialog, startX: event.clientX, startY: event.clientY,
      left: frame.left, top: frame.top, width: frame.width, height: frame.height, x: frame.left, y: frame.top,
    };
    event.preventDefault();
  }

  function moveDrag(event: PointerEvent) {
    if (drag?.pointer !== event.pointerId) return;
    drag.x = fit(drag.left + event.clientX - drag.startX, drag.width, width);
    drag.y = fit(drag.top + event.clientY - drag.startY, drag.height, height);
  }

  function endDrag(event: PointerEvent) {
    if (event.type === "lostpointercapture" && event.target !== event.currentTarget) return;
    if (drag?.pointer !== event.pointerId) return;
    if (event.type === "pointerup") {
      moveDrag(event);
      const dialog = set.dialogs.find((d) => d.target.hwnd === drag!.dialog.target.hwnd && d.enabled);
      if (dialog && (drag.x !== drag.left || drag.y !== drag.top)) {
        const s = scale(anchor ?? dialog);
        const at = center(dialog);
        const x = dialog.x + Math.round((drag.x + drag.width / 2 - at.x) / s);
        const y = dialog.y + Math.round((drag.y + drag.height / 2 - at.y) / s);
        send({ kind: "move", target: dialog.target, x, y });
      }
    }
    drag = undefined;
  }

  const box = (c: DialogControl, s: number) =>
    `left: ${c.x * s}px; top: ${c.y * s}px; width: ${c.width * s}px; height: ${c.height * s}px` +
    (c.fontSize ? `; font-size: ${c.fontSize * s}px` : "");
  /**
   * A label the guest sized for one line stays one line: host fonts measure
   * wider than the guest's, so it overflows by its alignment instead of
   * wrapping into a clipped second line.
   */
  const single = (c: DialogControl, d: GuestDialog) =>
    !c.text.includes("\n") && c.height < 2 * (c.fontSize ?? d.fontSize) * 1.25;
  const justify = ["flex-start", "center", "flex-end"];
  /** Group boxes sit under the controls they frame. */
  const background = (c: DialogControl) =>
    c.kind === "group" || c.kind === "frame" || c.kind === "unavailable";
  const framed = (d: GuestDialog) => [
    ...d.controls.filter(background),
    ...d.controls.filter((c) => !background(c)),
  ];
</script>

<svelte:window bind:innerWidth={width} bind:innerHeight={height} />

<div class="layer" role="presentation" bind:this={layer} onpointermove={moveDrag} onpointerup={endDrag} onpointercancel={endDrag} onlostpointercapture={endDrag}>
  {#if set.blocksGame}<div class="scrim fade" role="presentation" {@attach modal} onpointerdown={(event) => event.preventDefault()}></div>{/if}
  {#each panels as { dialog, z } (dialog.target.hwnd)}
    {@const s = scale(dialog)}
    {@const at = center(dialog)}
    {@const caption = dialog.text || dialog.movable}
    {@const panelWidth = dialog.width * s + 26}
    {@const panelHeight = dialog.height * s + 22 + (caption ? 30 : 0)}
    {@const moving = drag?.dialog.target.hwnd === dialog.target.hwnd ? drag : undefined}
    <div class="dialog" class:bold={dialog.bold} role="dialog" tabindex="-1" aria-modal={dialog.modal}
      aria-label={dialog.text} lang="ja" data-dialog={dialog.target.hwnd} data-overlay-keyboard
      style:left="{moving?.x ?? fit(at.x - panelWidth / 2, panelWidth, width)}px"
      style:top="{moving?.y ?? fit(at.y - panelHeight / 2, panelHeight, height)}px"
      style:width="{panelWidth}px"
      style:z-index={z + 1} style:font-size="{dialog.fontSize * s}px" {@attach region}
      onpointerdown={(event) => activate(event, dialog)} onfocusin={(event) => focusControl(event, dialog)} onkeydown={(event) => key(event, dialog)}>
      {#if caption}<div class="caption" role="presentation" class:movable={dialog.movable && dialog.enabled} onpointerdown={(event) => startDrag(event, dialog)}>{dialog.text}</div>{/if}
      <div class="client" inert={!dialog.enabled} style="width: {dialog.width * s}px; height: {dialog.height * s}px">
        {#each framed(dialog) as c (c.target.hwnd)}
          {#if c.kind === "push"}
            <button class="push" data-control={c.target.hwnd} style={box(c, s)} disabled={!c.enabled} onclick={() => send({ kind: "click", target: c.target })}>{c.text}</button>
          {:else if c.kind === "check" || c.kind === "radio"}
            <button class="toggle" data-control={c.target.hwnd} class:radio={c.kind === "radio"} style={box(c, s)} disabled={!c.enabled}
              role={c.kind === "radio" ? "radio" : "checkbox"} aria-checked={c.check === 1}
              onclick={() => send({ kind: "click", target: c.target })}>
              <span class="mark" class:on={c.check === 1} class:mixed={c.check === 2}></span>
              <span>{c.text}</span>
            </button>
          {:else if c.kind === "group"}
            <div class="group" style={box(c, s)}>{#if c.text}<span>{c.text}</span>{/if}</div>
          {:else if c.kind === "frame"}
            <div class="frame" style={box(c, s)}></div>
          {:else if c.kind === "label"}
            {#if single(c, dialog)}
              <div class="label single" class:off={!c.enabled} style="{box(c, s)}; justify-content: {justify[c.align]}"><span>{c.text}</span></div>
            {:else}
              <div class="label" class:off={!c.enabled} style="{box(c, s)}; text-align: {['left', 'center', 'right'][c.align]}">{c.text}</div>
            {/if}
          {:else if c.kind === "edit"}
            <input class="edit" data-control={c.target.hwnd} style={box(c, s)} disabled={!c.enabled} value={c.text} autocomplete="off" spellcheck="false"
              onchange={(e) => send({ kind: "text", target: c.target, text: e.currentTarget.value })} />
          {:else if c.kind === "combo"}
            <!-- A combo box's height includes its closed list. -->
            <select class="edit" data-control={c.target.hwnd} style="{box(c, s)}; height: {Math.min(c.height, 24) * s}px" disabled={!c.enabled} value={c.selection}
              onchange={(e) => send({ kind: "select", target: c.target, index: Number(e.currentTarget.value) })}>
              {#each c.items as item, i (i)}<option value={i}>{item}</option>{/each}
            </select>
          {:else if c.kind === "list"}
            <div class="list" data-control={c.target.hwnd} tabindex="-1" style={box(c, s)} role="listbox">
              {#each c.items as item, i (i)}
                <button role="option" aria-selected={i === c.selection} class:on={i === c.selection} disabled={!c.enabled}
                  onclick={() => send({ kind: "select", target: c.target, index: i })}>{item}</button>
              {/each}
            </div>
          {:else if c.kind === "text"}
            <!-- Rich edits end lines with a lone CR. -->
            <textarea class="edit text" data-control={c.target.hwnd} style={box(c, s)} readonly value={c.text.replace(/\r\n?/g, "\n")}></textarea>
          {:else if c.kind === "progress"}
            <progress class="progress" style={box(c, s)} max={(c.range?.[1] ?? 100) - (c.range?.[0] ?? 0)}
              value={c.value - (c.range?.[0] ?? 0)}></progress>
          {:else if c.kind === "image"}
            {#if c.image}<img class="picture" style={box(c, s)} src={c.image} alt="" />{/if}
          {:else if c.kind === "container"}
            <!-- A page's controls show; the page draws nothing. -->
          {:else if c.kind === "track"}
            <input class="track" data-control={c.target.hwnd} type="range" style={box(c, s)} disabled={!c.enabled}
              min={c.range?.[0] ?? 0} max={c.range?.[1] ?? 100} value={c.value}
              onchange={(e) => send({ kind: "track", target: c.target, value: Number(e.currentTarget.value) })} />
          {:else}
            <div class="label off" style={box(c, s)}>{c.text || t("不支持的控件")}</div>
          {/if}
        {/each}
      </div>
    </div>
  {/each}
</div>

<style>
  .layer {
    position: absolute;
    inset: 0;
    z-index: 20;
    pointer-events: none;
  }
  .scrim {
    position: absolute;
    inset: 0;
    background: rgba(0, 0, 0, 0.55);
    pointer-events: auto;
  }
  .dialog {
    position: absolute;
    box-sizing: border-box;
    pointer-events: auto;
    border-radius: 14px;
    background: var(--panel);
    border: 1px solid var(--line);
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.5);
    overflow: hidden;
  }
  .dialog.bold .client {
    font-weight: 600;
  }
  .caption {
    box-sizing: border-box;
    height: 30px;
    padding: 10px 16px 0;
    font-size: 14px;
    font-weight: 600;
    color: var(--fg2);
    overflow: hidden;
    white-space: nowrap;
    text-overflow: ellipsis;
    user-select: none;
  }
  .caption.movable {
    cursor: move;
    touch-action: none;
  }
  .client {
    position: relative;
    margin: 8px 12px 12px;
  }
  .client > * {
    position: absolute;
    box-sizing: border-box;
    font: inherit;
    color: var(--fg);
  }
  .push {
    all: unset;
    position: absolute;
    box-sizing: border-box;
    display: grid;
    place-items: center;
    border-radius: 8px;
    background: var(--field);
    cursor: pointer;
    white-space: nowrap;
  }
  .push:active {
    background: var(--accent-fill);
    color: var(--on-accent);
  }
  .toggle {
    all: unset;
    position: absolute;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    gap: 0.5em;
    cursor: pointer;
  }
  .mark {
    flex: 0 0 auto;
    width: 1.1em;
    height: 1.1em;
    border-radius: 4px;
    border: 1.5px solid var(--fg3);
    box-sizing: border-box;
  }
  .radio .mark {
    border-radius: 50%;
  }
  .mark.on {
    background: var(--accent-fill);
    border-color: var(--accent-fill);
    box-shadow: inset 0 0 0 2px var(--panel);
  }
  .mark.mixed {
    background: var(--fg3);
  }
  .push:disabled,
  .toggle:disabled,
  .off {
    opacity: 0.45;
  }
  .off {
    pointer-events: none;
  }
  .group,
  .frame {
    border: 1px solid var(--line);
    border-radius: 6px;
    pointer-events: none;
  }
  .group span {
    position: absolute;
    top: -0.7em;
    left: 0.6em;
    padding: 0 0.3em;
    background: var(--panel);
    color: var(--fg2);
  }
  .label {
    white-space: pre-wrap;
    line-height: 1.25;
    overflow: visible;
  }
  .label.single {
    display: flex;
    align-items: flex-start;
    white-space: pre;
  }
  .edit {
    border: 1px solid var(--line);
    border-radius: 6px;
    background: var(--field);
    padding: 0 0.4em;
  }
  .list {
    overflow-y: auto;
    border: 1px solid var(--line);
    border-radius: 6px;
    display: flex;
    flex-direction: column;
  }
  .list button {
    all: unset;
    padding: 0.35em 0.5em;
  }
  .list button.on {
    background: var(--accent-fill);
    color: var(--on-accent);
  }
  .text {
    resize: none;
    overflow-y: auto;
    white-space: pre-wrap;
  }
  .progress {
    margin: 0;
  }
  .picture {
    object-fit: fill;
  }
  .track {
    accent-color: var(--accent);
    margin: 0;
  }
  .push:focus-visible,
  .toggle:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .list button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }
</style>
