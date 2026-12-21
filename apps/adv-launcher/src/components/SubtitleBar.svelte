<script lang="ts">
  import type { Attachment } from "svelte/attachments";
  import { t } from "../lib/i18n.svelte";
  import { region } from "../lib/overlay";
  import { prefs, savePrefs, subtitleBackground, translationColor } from "../lib/prefs.svelte";
  import type { Area } from "../lib/screen.svelte";
  import { originalLang } from "../lib/subtitles";
  import type { TranslationTarget } from "../lib/translation";
  import Icon from "./Icon.svelte";

  interface Props {
    text: string;
    translation: string;
    problem: string;
    target: TranslationTarget | undefined;
    compact: boolean;
    frame: Area | undefined;
    inset: number;
    selectable: Attachment<HTMLElement>;
    selecting: boolean;
    needsConfirmation: boolean;
    waiting: boolean;
    profile: string;
    onopen: () => void;
  }
  let { text, translation, problem, target, compact, frame, inset, selectable, selecting, needsConfirmation, waiting, profile, onopen }: Props = $props();
  const style = $derived(prefs.subtitleStyle);
  const translatedColor = $derived(translationColor(target?.color ?? "zh", profile));
  const movable = $derived(!style.locked && !!text);
  const showOriginal = $derived(!style.translationOnly || !translation || !!problem);
  const openLabel = $derived(needsConfirmation ? t("确认文本来源") : t("字幕与翻译"));
  const lockLabel = $derived(style.locked ? t("解锁字幕框") : t("锁定字幕框"));
  let bar = $state<HTMLDivElement>();
  let dragging = $state(false);
  let drag: {
    id: number;
    x: number;
    y: number;
    box: DOMRect;
    area: DOMRect;
    scale: number;
    width: number;
    resize: boolean;
    pressedTextAt: number | undefined;
  } | null = null;

  function start(event: PointerEvent) {
    if (!movable || !bar?.parentElement || drag || event.button !== 0 || !event.isPrimary) return;
    const element = event.target as Element;
    if (element.closest("button")) return;
    const overText = !!element.closest("[data-subtitle]");
    if (overText && (selecting || event.pointerType === "mouse")) return;
    if (!overText) bar.setPointerCapture(event.pointerId);
    drag = {
      id: event.pointerId, x: event.clientX, y: event.clientY, box: bar.getBoundingClientRect(),
      area: bar.parentElement.getBoundingClientRect(),
      width: style.width, scale: style.scale, resize: !!element.closest(".resize"),
      pressedTextAt: overText ? event.timeStamp : undefined,
    };
  }

  function move(event: PointerEvent) {
    if (!bar || drag?.id !== event.pointerId) return;
    const dx = event.clientX - drag.x;
    const dy = event.clientY - drag.y;
    if (!dragging && drag.pressedTextAt !== undefined) {
      // Leave a stationary press and subsequent handle drags to the system.
      if (selecting || event.timeStamp - drag.pressedTextAt >= 300) {
        drag = null;
        return;
      }
      if (dx * dx + dy * dy < 64) return;
      bar.setPointerCapture(event.pointerId);
    }
    dragging = true;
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
    if (event.type === "lostpointercapture" && event.target !== bar) return;
    drag = null;
    if (dragging) savePrefs();
    dragging = false;
  }

  function toggleLock() {
    drag = null;
    dragging = false;
    style.locked = !style.locked;
    savePrefs();
  }
</script>

<!-- With the bar locked, only its buttons claim input. The shortcut also
     keeps the webview visible between lines, before the first hook hit. -->
<div class="area">
  <div class="caption" class:compact class:movable class:empty={!text} class:locked={style.locked && !needsConfirmation} role="group" aria-label={t("字幕")}
    style:background={subtitleBackground()}
    bind:this={bar}
    style:--frame-width={frame ? `${frame.width}px` : "100%"}
    style:--x={style.position?.x ?? 0.5} style:--y={style.position?.y ?? 0}
    style:--offset={style.position ? "0px" : `max(0px, max(4vh, ${(frame?.y ?? 0) + inset}px) - var(--safe-top))`}
    style:--count={showOriginal && (translation || problem) ? 2 : 1}
    style:--scale={style.scale / 100} style:--width={style.width / 100} style:--lines={style.lines}
    class:dragging onpointerdown={start} onpointermove={move}
    onpointerup={finish} onpointercancel={finish} onlostpointercapture={finish}
    {@attach movable ? region : undefined}
  >
    <button class:attention={needsConfirmation} class:waiting={waiting && !translation} aria-label={openLabel} title={openLabel} onclick={onopen} {@attach movable ? undefined : region}>
      <Icon name="captions" size={20} />
    </button>
    {#if text}
      <div class="line" role="group" style:color={style.original} title={movable ? t("拖动字幕框") : undefined}
        {@attach movable ? selectable : undefined}>
        {#if showOriginal}<span data-subtitle="original" lang={originalLang(text)}>{text}</span>{/if}
        {#if problem}
          <span class="problem" role="alert">{problem}</span>
        {:else if translation}
          <span data-subtitle="translation" class="translation" lang={target?.lang} style:color={translatedColor}>{translation}</span>
        {/if}
      </div>
    {/if}
    <button aria-label={lockLabel} title={lockLabel} aria-pressed={style.locked}
      onclick={toggleLock} {@attach movable ? undefined : region}>
      <Icon name={style.locked ? "lock" : "unlock"} size={17} />
    </button>
    {#if movable}
      <div class="resize" role="slider" tabindex="0" aria-label={t("缩放字幕框")} title={t("缩放字幕框")}
        aria-valuemin={45} aria-valuemax={100} aria-valuenow={style.width}>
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
    container-type: size;
  }
  .caption {
    position: absolute;
    left: calc(100% * var(--x));
    top: calc(100% * var(--y) + var(--offset));
    transform: translate(calc(-100% * var(--x)), calc(-100% * var(--y)));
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
  .caption:not(.empty) { container-type: inline-size; flex-wrap: wrap; }
  .line {
    flex: 1;
    display: grid;
    align-items: center;
    align-self: stretch;
    min-width: 0;
    overflow: hidden;
    padding: 0.34em 0.42em;
    font-weight: 500;
    line-height: 1.55;
    letter-spacing: 0.025em;
    text-shadow: 0 0 2px #000, 0 1px 3px rgb(0 0 0 / 80%);
    row-gap: 0.16em;
    text-align: center;
    white-space: pre-wrap;
    text-wrap: balance;
    overflow-wrap: anywhere;
  }
  .line span {
    justify-self: center;
    max-width: 100%;
    /* Share the safe height between both languages, down to whole lines. */
    --available: calc((100cqh - var(--offset) - 8px - 0.84em - var(--controls, 0px)) / var(--count));
    max-height: var(--available);
    max-height: round(down, var(--available), 1lh);
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: var(--lines);
    line-clamp: var(--lines);
    overflow: hidden;
  }
  .line:has(.translation) [data-subtitle="original"] { font-size: 0.9em; }
  .line .translation { font-weight: 600; }
  .line .problem { color: #ffd7c4; font-size: 0.85em; }
  /* Balance the resize grip without shrinking the draggable area. */
  @container (min-width: 272px) {
    .movable button:first-child { margin-left: 10px; }
    .movable .line { padding-left: calc(0.42em + 30px); }
  }
  .movable { cursor: grab; pointer-events: auto; touch-action: none; }
  .dragging { cursor: grabbing; }
  .movable:not(.dragging) [data-subtitle] {
    cursor: text;
    user-select: text;
    -webkit-user-select: text;
    -webkit-touch-callout: default;
  }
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
  .locked button:not(:hover, :active, :focus-visible, .waiting) { opacity: 0.4; }
  @media (prefers-reduced-motion: no-preference) {
    .waiting:not(.attention) :global(svg) { animation: pulse 1.3s ease-in-out infinite alternate; }
    @keyframes pulse { to { background: rgb(156 213 255 / 38%); color: white; } }
  }
  .attention { position: relative; }
  .attention::after {
    content: "";
    position: absolute;
    top: 4px;
    right: 4px;
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: #97ceff;
    box-shadow: 0 0 0 2px rgb(23 37 54 / 85%);
  }
  .resize {
    cursor: nwse-resize;
    align-self: flex-end;
    place-items: end;
    box-sizing: border-box;
    padding: 5px;
    color: rgb(255 255 255 / 62%);
  }
  .resize { -webkit-touch-callout: none; }
  button:hover, button:active, .resize:hover, .resize:active { background: rgba(255, 255, 255, 0.14); }
  button:focus-visible, .resize:focus-visible { outline: 2px solid #8fb0f5; }
  @container (width < 272px) {
    .line {
      --controls: 40px;
      order: 1;
      flex-basis: 100%;
      box-sizing: border-box;
      min-height: 0;
    }
    button:first-child { margin-right: auto; }
  }
</style>
