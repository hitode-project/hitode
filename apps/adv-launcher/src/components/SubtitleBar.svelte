<script lang="ts">
  import { tick } from "svelte";
  import type { Attachment } from "svelte/attachments";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { MAC_SHORTCUTS } from "../lib/key-layouts";
  import { EASE, MOTION } from "../lib/motion";
  import { region, schedule } from "../lib/overlay";
  import { prefs, savePrefs, subtitleBackground, translationColor } from "../lib/prefs.svelte";
  import { reduced } from "../lib/reduced-motion";
  import type { SubtitleReader } from "../lib/subtitle-reader.svelte";
  import type { Area } from "../lib/screen.svelte";
  import { originalLang } from "../lib/subtitles";
  import type { TranslationTarget } from "../lib/translation";
  import Icon from "./Icon.svelte";
  import MarkedText from "./MarkedText.svelte";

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
    /** A tap on the original text looks a word up. */
    lookup: boolean;
    /** The looked-up part of the text. */
    mark: { start: number; length: number } | undefined;
    needsConfirmation: boolean;
    waiting: boolean;
    profile: string;
    onopen: () => void;
    onfix: (() => void) | undefined;
    reader: SubtitleReader;
    /** A translation service is set up. */
    translator: boolean;
    automatic: boolean;
    onauto: () => void;
    ontranslate: (() => void) | undefined;
  }
  let { text, translation, problem, target, compact, frame, inset, selectable, selecting, lookup, mark, needsConfirmation, waiting, profile, reader, onopen, onfix, translator, automatic, onauto, ontranslate }: Props = $props();
  const style = $derived(prefs.subtitleStyle);
  const translatedColor = $derived(translationColor(target?.color ?? "zh", profile));
  const passthrough = $derived(style.locked && !style.selectLocked && !lookup);
  const interactive = $derived(!passthrough && !!text);
  // Looking words up keeps a locked bar interactive, but not its translation button.
  const translatable = $derived(translator && interactive && (!style.locked || !!style.selectLocked));
  let moving = $state.raw<{ x: number; y: number }>();
  const position = $derived(moving ?? reader.options.position ?? style.position);
  const movable = $derived(!style.locked && !!text);
  const translationOnly = $derived(style.translationOnly && !lookup);
  const reserve = $derived(translationOnly && waiting && !needsConfirmation);
  const showOriginal = $derived(!!text && (!translationOnly || (!translation && !waiting) || !!problem || needsConfirmation));
  const openLabel = $derived(needsConfirmation ? t("确认文本来源") : t("字幕与翻译"));
  const canTranslate = $derived(!!ontranslate && !waiting);
  const translateLabel = $derived(translation ? t("重新翻译") : t("翻译本句"));
  const translateKey = $derived(device.platform === "macos" ? MAC_SHORTCUTS["subtitle-translate"] : "");
  const holdLabel = $derived(automatic ? t("长按关闭自动翻译") : t("长按开启自动翻译"));
  const lockLabel = $derived(style.locked ? t("解锁字幕框") : t("锁定字幕框"));
  let bar = $state<HTMLDivElement>();
  let line = $state<HTMLDivElement>();
  let side = $state<HTMLDivElement>();
  let width = $state(0);
  let height = $state(0);
  /** What the bar looked like before a change, even in the middle of the last one. */
  let before: ReturnType<typeof look> | undefined;
  let motions: Animation[] = [];
  function look(bar: HTMLElement) {
    return {
      height: bar.offsetHeight,
      buttons: Array.from(bar.querySelectorAll(":scope > button, .side > button"), (button) =>
        ({ button, box: button.getBoundingClientRect() })),
    };
  }
  function arrange() {
    const from = before;
    before = undefined;
    for (const motion of motions) motion.cancel();
    motions = [];
    if (!bar) return;
    stack();
    if (!from || dragging || reduced.current) return;
    const motion = { duration: MOTION.base, easing: EASE.glide };
    const height = bar.offsetHeight;
    if (from.height !== height) motions.push(bar.animate([{ height: `${from.height}px` }, { height: `${height}px` }], motion));
    for (const { button, box } of look(bar).buttons) {
      const old = from.buttons.find(b => b.button === button)?.box;
      if (!old || (old.x === box.x && old.y === box.y)) continue;
      motions.push(button.animate([{ transform: `translate(${old.x - box.x}px, ${old.y - box.y}px)` }, { transform: "none" }], motion));
    }
  }
  // Stack the two buttons when the text is tall enough for both. The text is
  // measured at its stacked width, so the answer does not depend on the last one.
  function stack() {
    if (!translatable || !side || !line?.firstElementChild) return;
    side.style.flexDirection = "column";
    const top = line.firstElementChild.getBoundingClientRect().top;
    const bottom = line.lastElementChild!.getBoundingClientRect().bottom;
    const { paddingTop, paddingBottom } = getComputedStyle(line);
    const tall = bottom - top + parseFloat(paddingTop) + parseFloat(paddingBottom);
    if (tall < side.offsetHeight) side.style.flexDirection = "row";
  }
  let dragging = $state(false);
  let alternatives = $state(false);
  $effect(() => {
    alternatives = reader.hasAlternatives;
    if (!reader.hasAlternatives) return;
    const timer = setTimeout(() => alternatives = false, 3500);
    return () => clearTimeout(timer);
  });
  $effect.pre(() => {
    void [text, translation, problem, waiting, needsConfirmation, alternatives, showOriginal, style.scale, style.width, style.locked, width, height, translatable];
    if (bar) before ??= look(bar);
    void tick().then(() => {
      arrange();
      schedule();
    });
  });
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

  function resize(width: number, scale: number) {
    style.width = Math.max(45, Math.min(100, Math.round(width)));
    style.scale = Math.max(75, Math.min(175, Math.round(scale)));
  }

  function resizeKey(event: KeyboardEvent) {
    let width = style.width;
    switch (event.key) {
      case "ArrowLeft": case "ArrowDown": width -= 5; break;
      case "ArrowRight": case "ArrowUp": width += 5; break;
      case "Home": width = 45; break;
      case "End": width = 100; break;
      default: return;
    }
    event.preventDefault();
    event.stopPropagation();
    width = Math.max(45, Math.min(100, width));
    resize(width, style.scale * width / style.width);
    savePrefs();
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
      resize(drag.width * ratio, drag.scale * ratio);
    } else {
      moving = {
        x: Math.min(1, Math.max(0, (box.left - area.left + dx) / Math.max(1, area.width - box.width))),
        y: Math.min(1, Math.max(0, (box.top - area.top + dy) / Math.max(1, area.height - box.height))),
      };
    }
  }

  function finish(event: PointerEvent) {
    if (drag?.id !== event.pointerId) return;
    if (event.type === "lostpointercapture" && event.target !== bar) return;
    drag = null;
    if (moving) reader.save({ position: moving });
    else if (dragging) savePrefs();
    moving = undefined;
    dragging = false;
  }

  // A tap translates the line, a hold or a right click switches automatic
  // translation. Android reports its own long press as a context menu.
  let hold: ReturnType<typeof setTimeout> | undefined;
  let held = false;
  let holding = $state(false);
  function switchAutomatic() {
    release();
    if (held) return;
    held = true;
    onauto();
  }
  function press(event: PointerEvent) {
    release();
    held = false;
    if (event.button !== 0 || !event.isPrimary) return;
    holding = true;
    hold = setTimeout(switchAutomatic, 450);
  }
  function release() {
    clearTimeout(hold);
    holding = false;
  }
  function translate() {
    if (held) held = false;
    else if (canTranslate) ontranslate?.();
  }

  function toggleLock() {
    drag = null;
    dragging = false;
    moving = undefined;
    style.locked = !style.locked;
    savePrefs();
  }
</script>

<!-- In pass-through mode only the side buttons claim input. The shortcut also
     keeps the webview visible between lines, before the first hook hit. -->
<div class="area" bind:clientWidth={width} bind:clientHeight={height}>
  <div class="caption" class:compact class:movable class:interactive class:empty={!text && !needsConfirmation} class:locked={passthrough && !needsConfirmation} role="group" aria-label={t("字幕")}
    style:background={subtitleBackground()}
    bind:this={bar}
    style:--frame-width={frame ? `${frame.width}px` : "100%"}
    style:--x={position?.x ?? 0.5} style:--y={position?.y ?? 0}
    style:--offset={position ? "0px" : `max(0px, max(4vh, ${(frame?.y ?? 0) + inset}px) - var(--safe-top))`}
    style:--count={showOriginal && (translation || problem || needsConfirmation) ? 2 : 1}
    style:--scale={style.scale / 100} style:--width={style.width / 100}
    class:dragging onpointerdown={start} onpointermove={move}
    onpointerup={finish} onpointercancel={finish} onlostpointercapture={finish}
    {@attach interactive ? region : undefined}
  >
    <button class:waiting={waiting && !translation && !needsConfirmation} aria-label={openLabel} title={openLabel} onclick={onopen} {@attach interactive ? undefined : region}>
      <Icon name="captions" size={20} />
    </button>
    {#if text || needsConfirmation}
      <div class="line" bind:this={line} class:reserve class:left={style.align === "left"} class:waiting role="group" style:color={style.original} title={movable ? t("拖动字幕框") : undefined}
        {@attach interactive ? selectable : undefined}>
        {#if showOriginal}<span data-subtitle="original" lang={originalLang(text)}><MarkedText {text} {mark} /></span>{/if}
        {#if needsConfirmation}
          {#if passthrough}
            <span class="prompt">{t("自动翻译已暂停，请用字幕按钮确认文本来源")}</span>
          {:else}
            <button class="prompt" onclick={onopen} {@attach interactive ? undefined : region}>
              <span>{t("自动翻译已暂停，点此确认文本来源")}</span>
            </button>
          {/if}
        {:else if problem}
          {#if passthrough || (!ontranslate && !onfix)}
            <span class="problem" role="alert">{problem}</span>
          {:else}
            <button class="problem" aria-label={onfix ? t("去修改") : t("重试")} onclick={onfix ?? ontranslate}>
              <span role="alert">{problem}</span>
              <strong>{#if onfix}{t("去修改")}{:else}<Icon name="refresh" size={16} stroke={1.7} />{t("重试")}{/if}</strong>
            </button>
          {/if}
        {:else}
          {#if reserve}<span aria-hidden="true">{text}</span>{/if}
          {#if translation}
            <span data-subtitle="translation" class="translation" lang={target?.lang} style:color={translatedColor}>{translation}</span>
          {:else if reserve}
            <span class="translation" aria-label={t("翻译中…")}>…</span>
          {/if}
        {/if}
        {#if alternatives && !waiting && !problem && !needsConfirmation}
          <span class="prompt">{t("发现其他文本来源，已保留当前来源")}</span>
        {/if}
      </div>
    {/if}
    <div class="side" bind:this={side}>
      {#if translatable}
        <button class="translate" class:holding class:automatic aria-disabled={!canTranslate} aria-label={`${translateLabel} · ${holdLabel}`}
          title={`${translateLabel}${translateKey && ` ${translateKey}`} · ${holdLabel}`}
          onclick={translate} onpointerdown={press} onpointerup={release} onpointerleave={release} onpointercancel={release}
          oncontextmenu={event => { event.preventDefault(); switchAutomatic(); }} {@attach () => release}>
          <Icon name="translate" size={18} />
        </button>
      {/if}
      <button aria-label={lockLabel} title={translator && translateKey ? `${lockLabel} · ${t("锁定后可按 {0} 翻译", translateKey)}` : lockLabel} aria-pressed={style.locked}
        onclick={toggleLock} {@attach interactive ? undefined : region}>
        <Icon name={style.locked ? "lock" : "unlock"} size={17} />
      </button>
    </div>
    {#if movable}
      <div class="resize" role="slider" tabindex="0" aria-label={t("缩放字幕框")} title={t("缩放字幕框")}
        aria-valuemin={45} aria-valuemax={100} aria-valuenow={style.width} onkeydown={resizeKey}>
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
    align-content: center;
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
    /* A long line opens the bar until the next one. Both languages share the
       safe height, down to whole lines. */
    --available: calc((100cqh - var(--offset) - 8px - 0.84em - var(--controls, 0px)) / var(--count));
    max-height: var(--available);
    max-height: round(down, var(--available), 1lh);
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: var(--lines, none);
    line-clamp: var(--lines, none);
    overflow: hidden;
  }
  .line:has(.translation) [data-subtitle="original"] { font-size: 0.9em; }
  .line .translation { font-weight: 600; }
  /* Reserve the source line's footprint until the stream completes. */
  .reserve span { grid-area: 1 / 1; }
  .reserve [aria-hidden] { visibility: hidden; }
  .line .prompt, .line .problem {
    --lines: 3;
    justify-self: center;
    width: auto;
    height: auto;
    max-width: 100%;
    min-width: 0;
    color: #c6dcff;
    font-size: max(13px, 0.85em);
  }
  .line button { box-sizing: border-box; min-height: 40px; padding-inline: 0.6em; font-weight: 600; }
  .line button.prompt { background: rgb(134 185 255 / 16%); }
  .line .problem { color: #ffd7c4; }
  .line button.problem {
    display: flex;
    flex-wrap: wrap;
    justify-content: center;
    gap: 4px 10px;
    padding-inline: 0;
    min-height: 44px;
    background: transparent;
  }
  .problem strong {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 6px 13px;
    border-radius: 999px;
    color: #102744;
    background: #c6dcff;
    text-shadow: none;
    white-space: nowrap;
    font-size: max(14px, 1em);
  }
  .problem:is(:hover, :focus-visible) strong { background: #fff; }
  /* Balance the resize grip without shrinking the draggable area. */
  @container (min-width: 272px) {
    .movable > button:first-child { margin-left: 10px; }
    .movable .line { padding-left: calc(0.42em + 30px); }
  }
  .interactive { pointer-events: auto; }
  .movable { cursor: grab; touch-action: none; }
  .line.waiting, .line.left { text-wrap: wrap; }
  .line.left [data-subtitle], .line.left [aria-hidden] { justify-self: stretch; text-align: left; }
  .side { flex: none; display: flex; }
  .caption .translate { color: #c6dcff; }
  .translate[aria-disabled="true"]:not(.automatic) { opacity: 0.4; cursor: default; }
  .caption .translate.automatic { color: #102744; }
  .side :global(svg) { padding: 6px; border-radius: 10px; }
  .movable .side :global(svg) { margin-right: -6px; }
  .dragging { cursor: grabbing; }
  .interactive:not(.dragging) [data-subtitle] {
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
  .movable .side button { justify-items: end; }
  .caption > button:first-child, button[aria-pressed="true"] { color: #c6dcff; }
  .caption > button:first-child :global(svg) {
    padding: 6px;
    border-radius: 10px;
    background: rgb(166 201 255 / 14%);
  }
  .locked button:not(:hover, :active, :focus-visible, .waiting) { opacity: 0.4; }
  @media (prefers-reduced-motion: no-preference) {
    .translate, .translate :global(svg) { transition: color var(--motion-base) ease, background var(--motion-base) ease, opacity var(--motion-base) ease, scale var(--motion-base) var(--ease-glide); }
    /* Shrinks through the hold and springs back as it takes effect. */
    .translate.holding :global(svg) { scale: 0.8; transition-duration: 450ms; }
    button.waiting :global(svg) { animation: pulse 1.3s ease-in-out infinite alternate; }
    @keyframes pulse { to { background: rgb(156 213 255 / 38%); color: white; } }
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
  .side button:is(:hover, :active) { background: none; }
  .side button:is(:hover, :active) :global(svg) { background: rgba(255, 255, 255, 0.14); }
  .side .translate.automatic :global(svg) { background: #c6dcff; }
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
    .caption > button:first-child { margin-right: auto; }
    .side { flex-direction: row !important; }
  }
</style>
