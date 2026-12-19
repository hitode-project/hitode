<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { region } from "../lib/overlay";
  import { prefs, savePrefs, subtitleBackground } from "../lib/prefs.svelte";
  import type { Area } from "../lib/screen.svelte";
  import Icon from "./Icon.svelte";

  interface Props {
    text: string;
    compact: boolean;
    frame: Area | undefined;
    inset: number;
    onopen: () => void;
  }
  let { text, compact, frame, inset, onopen }: Props = $props();
  const style = $derived(prefs.subtitleStyle);
  const movable = $derived(!style.locked && !!text);
  const lockLabel = $derived(style.locked ? t("解锁字幕框") : t("锁定字幕框"));
  let bar = $state<HTMLDivElement>();
  let width = $state(0);
  let height = $state(0);
  let drag: {
    id: number;
    x: number;
    y: number;
    box: DOMRect;
    area: DOMRect;
    scale: number;
    width: number;
    resize: boolean;
  } | null = null;

  function start(event: PointerEvent, resize: boolean) {
    if (!bar?.parentElement || drag || event.button !== 0) return;
    (event.currentTarget as HTMLElement).setPointerCapture(event.pointerId);
    drag = {
      id: event.pointerId, x: event.clientX, y: event.clientY, box: bar.getBoundingClientRect(),
      area: bar.parentElement.getBoundingClientRect(),
      width: style.width, scale: style.scale, resize,
    };
  }

  function move(event: PointerEvent) {
    if (drag?.id !== event.pointerId) return;
    const dx = event.clientX - drag.x;
    const dy = event.clientY - drag.y;
    const { box, area } = drag;
    if (drag.resize) {
      const ratio = 1 + (dx + dy) * 2 / box.width;
      style.width = Math.max(45, Math.min(100, Math.round(drag.width * ratio)));
      style.scale = Math.max(75, Math.min(175, Math.round(drag.scale * ratio)));
    } else {
      style.position = {
        x: Math.min(1, Math.max(0, (box.left - area.left + dx) / Math.max(1, area.width - box.width))),
        y: Math.min(1, Math.max(0, (box.top - area.top + dy) / Math.max(1, area.height - box.height))),
      };
    }
  }

  function finish(event: PointerEvent) {
    if (drag?.id !== event.pointerId) return;
    drag = null;
    savePrefs();
  }
</script>

<!-- With the bar locked, only its buttons claim input. The shortcut also
     keeps the webview visible between lines, before the first hook hit. -->
<div class="area">
  <div class="caption" class:compact class:movable class:empty={!text} class:narrow={width < 280} role="group" aria-label={t("日语字幕")}
    style:background={subtitleBackground()}
    bind:this={bar} bind:clientWidth={width} bind:clientHeight={height}
    style:--frame-width={frame ? `${frame.width}px` : "100%"}
    style:left="calc((100% - {width}px) * {style.position?.x ?? 0.5})"
    style:top={style.position ? `calc((100% - ${height}px) * ${style.position.y})` :
      `max(0px, max(4vh, ${(frame?.y ?? 0) + inset}px) - var(--safe-top))`}
    style:--scale={style.scale / 100} style:--width={style.width / 100} style:--lines={style.lines}
    onpointermove={move} onlostpointercapture={finish}
    {@attach movable ? region : undefined}
  >
    <button aria-label={t("字幕与翻译")} title={t("字幕与翻译")} onclick={onopen} {@attach movable ? undefined : region}>
      <Icon name="captions" size={20} />
    </button>
    {#if text}
      <div class="line" lang="ja" role="group" style:color={style.original} title={movable ? t("拖动字幕框") : undefined}
        onpointerdown={(event) => movable && start(event, false)}>
        <span>{text}</span>
      </div>
    {/if}
    <button aria-label={lockLabel} title={lockLabel} aria-pressed={style.locked}
      onclick={() => { style.locked = !style.locked; savePrefs(); }} {@attach movable ? undefined : region}>
      <Icon name={style.locked ? "lock" : "unlock"} size={17} />
    </button>
    {#if movable}
      <div class="resize" role="slider" tabindex="0" aria-label={t("缩放字幕框")} title={t("缩放字幕框")}
        aria-valuemin={45} aria-valuemax={100} aria-valuenow={style.width}
        onpointerdown={(event) => start(event, true)}>
        <Icon name="resize" size={15} />
      </div>
    {/if}
  </div>
</div>

<style>
  .area {
    position: absolute;
    inset: var(--safe-top) var(--safe-right) var(--safe-bottom) var(--safe-left);
    pointer-events: none;
  }
  .caption {
    position: absolute;
    width: calc(min(1080px, 100%) * var(--width));
    display: flex;
    align-items: center;
    box-sizing: border-box;
    padding: 4px;
    border-radius: 17px;
    box-shadow: inset 0 1px 0 rgb(255 255 255 / 14%), inset 0 0 0 1px rgb(255 255 255 / 8%),
      0 4px 14px rgb(0 0 0 / 16%);
    color: #fff;
    font-size: calc(clamp(15px, 3.1vmin, 26px) * var(--scale));
    max-height: 100%;
    overflow: hidden;
  }
  .compact { width: calc(min(1080px, 66%, var(--frame-width)) * var(--width)); }
  .empty { width: max-content; }
  .line {
    flex: 1 1 auto;
    display: grid;
    align-items: center;
    align-self: stretch;
    min-width: 0;
    overflow: hidden;
    padding: 0.34em 0.42em;
    font-weight: 500;
    line-height: 1.55;
    letter-spacing: 0.025em;
    text-shadow: 0 1px 3px rgb(0 0 0 / 50%);
    text-align: center;
    white-space: pre-wrap;
    text-wrap: balance;
    overflow-wrap: anywhere;
  }
  .line span {
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: var(--lines);
    line-clamp: var(--lines);
    overflow: hidden;
  }
  /* Balance the resize grip without shrinking the draggable area. */
  .movable:not(.narrow) button:first-child { margin-left: 10px; }
  .movable:not(.narrow) .line { padding-left: calc(0.42em + 30px); }
  .movable .line { cursor: grab; pointer-events: auto; }
  .movable .line:active { cursor: grabbing; }
  button, .resize {
    all: unset;
    display: grid;
    place-items: center;
    flex: none;
    width: 40px;
    height: 40px;
    border-radius: 12px;
    color: rgb(255 255 255 / 75%);
    cursor: pointer;
    pointer-events: auto;
  }
  .movable button[aria-pressed] { justify-items: end; }
  button:first-child, button[aria-pressed="true"] { color: #c6dcff; }
  button:first-child :global(svg) {
    padding: 6px;
    border-radius: 10px;
    background: rgb(166 201 255 / 14%);
  }
  .resize {
    cursor: nwse-resize;
    align-self: flex-end;
    place-items: end;
    box-sizing: border-box;
    padding: 5px;
    color: rgb(255 255 255 / 62%);
  }
  .line, .resize { touch-action: none; -webkit-touch-callout: none; }
  button:hover, button:active, .resize:hover, .resize:active { background: rgba(255, 255, 255, 0.14); }
  button:focus-visible, .resize:focus-visible { outline: 2px solid #8fb0f5; }
  .narrow { flex-wrap: wrap; }
  .narrow .line {
    order: 1;
    flex-basis: 100%;
    box-sizing: border-box;
    min-height: 0;
  }
  .narrow button:first-child { margin-right: auto; }
</style>
