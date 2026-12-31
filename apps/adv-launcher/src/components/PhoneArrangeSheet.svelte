<script lang="ts">
  import { MediaQuery } from "svelte/reactivity";
  import { fade, fly } from "svelte/transition";
  import { dialogFocus } from "../lib/dialog-focus";
  import { t } from "../lib/i18n.svelte";
  import Icon from "./Icon.svelte";
  import SettingsSeg from "./SettingsSeg.svelte";
  import { COLLAGE_GEARS, COLLAGE_GEAR_LABELS, snapCollageScale } from "../lib/collage";
  import type { LibrarySort } from "../lib/arrange";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { prefs, savePrefs } from "../lib/prefs.svelte";
  import type { PlayabilityFilter } from "../lib/types";
  import { motionMs } from "../lib/reduced-motion";

  // The phone "排列" sheet: library order and covers per row. The grid stays
  // visible above it, so a change animates in place.
  interface Props {
    /** Column counts that fit, fewest first. */
    choices: number[];
    onsize?: ((value: number) => void) | undefined;
    columns: number;
    oncolumns: (columns: number) => void;
    onclose: () => void;
  }

  let { choices, onsize, columns, oncolumns, onclose }: Props = $props();

  const sorts: { value: LibrarySort; label: string }[] = [
    { value: "recent", label: t("最近游玩") },
    { value: "custom", label: t("自定义") },
    { value: "title", label: t("标题") },
    { value: "brand", label: t("品牌") },
    { value: "year", label: t("发行年份") },
  ];

  $effect(() => nav.onBack(() => (onclose(), true), () => sheet));

  let sheet = $state<HTMLElement>();
  $effect(() => {
    sheet?.focus();
  });

  const landscape = new MediaQuery("(max-height: 540px) and (min-width: 540px)");

  let drag: { id: number; x: number; y: number } | null = null;
  let dragging = $state(false);
  let offset = $state(0);

  function dragStart(event: PointerEvent & { currentTarget: HTMLElement }) {
    if (landscape.current || !event.isPrimary || event.button !== 0) return;
    drag = { id: event.pointerId, x: event.clientX, y: event.clientY };
    dragging = true;
    try {
      event.currentTarget.setPointerCapture(event.pointerId);
    } catch {
      // Ignore synthetic events without an active pointer.
    }
  }
  function dragMove(event: PointerEvent) {
    if (drag?.id !== event.pointerId) return;
    const dy = event.clientY - drag.y;
    offset = dy > Math.abs(event.clientX - drag.x) ? dy : 0;
  }
  function dragEnd(event: PointerEvent) {
    if (event.type === "lostpointercapture" && event.target !== event.currentTarget) return;
    if (drag?.id !== event.pointerId) return;
    const dy = event.clientY - drag.y;
    const dismiss = event.type === "pointerup" && dy >= 64 && dy > Math.abs(event.clientX - drag.x);
    drag = null;
    dragging = false;
    offset = 0;
    if (dismiss) onclose();
  }

  function pick(sort: LibrarySort) {
    prefs.librarySort = sort;
    savePrefs();
  }
  function pickPlayability(mode: PlayabilityFilter) {
    prefs.libraryPlayability = mode;
    savePrefs();
  }
  function onkeydown(e: KeyboardEvent) {
    if (e.key === "Escape" && !sheet?.inert && !e.defaultPrevented && !e.isComposing) {
      e.preventDefault();
      onclose();
    }
  }
</script>

<svelte:window {onkeydown} />

<div class="pa">
  <button class="scrim" aria-label={t("关闭")} onclick={onclose} transition:fade={{ duration: motionMs("base") }}></button>
  <div
    class="sheet"
    class:dragging
    role="dialog"
    aria-modal="true"
    aria-label={t("排列")}
    tabindex="-1"
    {@attach dialogFocus}
    bind:this={sheet}
    style:translate={offset ? `0 ${offset}px` : undefined}
    transition:fly={landscape.current ? { x: 280, duration: motionMs("medium") } : { y: 260, duration: motionMs("medium") }}
  >
    <div
      class="grab-area"
      aria-hidden="true"
      onpointerdown={dragStart}
      onpointermove={dragMove}
      onpointerup={dragEnd}
      onpointercancel={dragEnd}
      onlostpointercapture={dragEnd}
    >
      <div class="grab"></div>
    </div>
    <div class="head">{t("排序")}</div>
    <div role="radiogroup" aria-label={t("排序")}>
      {#each sorts as s (s.value)}
        <button class="si" role="radio" aria-checked={prefs.librarySort === s.value} onclick={() => pick(s.value)}>
          <span>{s.label}</span>
          <span class="ck" class:on={prefs.librarySort === s.value}><Icon name="check" size={20} stroke={1.7} /></span>
        </button>
      {/each}
    </div>
    <div class="hint">{t("按住封面拖动即可自定义顺序")}</div>
    <div class="row play-section">
      <div class="play-head">
        <span>{t("可玩状态")}</span>
        <button
          type="button"
          class="refresh-sheet"
          class:spinning={library.refreshing}
          disabled={library.refreshing}
          aria-label={t("刷新可玩状态")}
          onclick={() => void library.refreshAvailability()}
        >
          <Icon name="refresh" size={14} stroke={1.6} />
          <span>{t("刷新状态")}</span>
        </button>
      </div>
      <SettingsSeg
        label={t("可玩状态")}
        variant="phone-sheet"
        options={[
          { value: "all", label: t("全部") },
          { value: "playable", label: t("可玩") },
          { value: "unplayable", label: t("不可玩") },
        ]}
        value={prefs.libraryPlayability}
        onpick={(v) => pickPlayability(v as PlayabilityFilter)}
      />
    </div>
    {#if onsize}
      <div class="row">
        <span>{t("封面大小")}</span>
        <SettingsSeg
          label={t("封面大小")}
          variant="phone-sheet"
          options={COLLAGE_GEARS.map((g, i) => ({ value: String(g), label: COLLAGE_GEAR_LABELS[i]! }))}
          value={String(snapCollageScale(prefs.stickerScale))}
          onpick={(v) => onsize(Number(v))}
        />
      </div>
    {:else if choices.length > 1}
      <div class="row">
        <span>{t("列数")}</span>
        <SettingsSeg
          label={t("列数")}
          variant="phone-sheet"
          options={choices.map((n) => ({ value: String(n), label: String(n) }))}
          value={String(columns)}
          onpick={(n) => oncolumns(Number(n))}
        />
      </div>
    {/if}
    <button class="cancel" onclick={onclose}>{t("完成")}</button>
  </div>
</div>

<style>
  .pa {
    display: contents;
  }
  .scrim {
    all: unset;
    position: fixed;
    inset: 0;
    z-index: var(--z-sheet);
    background: var(--scrim-soft);
    cursor: pointer;
  }
  .sheet {
    position: fixed;
    left: 0;
    right: 0;
    bottom: 0;
    z-index: calc(var(--z-sheet) + 1);
    box-sizing: border-box;
    max-width: 480px;
    margin: 0 auto;
    max-height: calc(100% - var(--safe-top) - 8px);
    overflow: auto;
    padding: 6px max(10px, var(--safe-right)) max(var(--safe-bottom), 16px) max(10px, var(--safe-left));
    border-radius: var(--sheet-radius) var(--sheet-radius) 0 0;
    background: var(--sheet);
    color: var(--fg);
    box-shadow: var(--sheet-shadow);
    outline: none;
    scrollbar-width: none;
    transition: translate var(--motion-medium) var(--ease-enter);
  }
  .sheet::-webkit-scrollbar {
    display: none;
  }
  .sheet.dragging {
    transition: none;
  }
  .grab-area {
    display: grid;
    place-items: center;
    min-height: 24px;
    touch-action: none;
    cursor: grab;
  }
  .grab {
    width: 36px;
    height: 5px;
    border-radius: 3px;
    background: var(--line);
  }
  .head {
    padding: 10px 14px 4px;
    font-size: 13px;
    color: var(--fg3);
  }
  .si {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    justify-content: space-between;
    width: 100%;
    height: 48px;
    padding: 0 14px;
    border-radius: 12px;
    font-size: 16px;
    cursor: pointer;
  }
  .si:active {
    background: var(--press);
  }
  .ck {
    display: flex;
    color: var(--accent);
    opacity: 0;
    transition: opacity var(--motion-fast) ease;
  }
  .ck.on {
    opacity: 1;
  }
  .hint {
    padding: 2px 14px 12px;
    font-size: 13px;
    color: var(--fg3);
  }
  .row {
    display: flex;
    flex-wrap: wrap;
    padding-block: 6px;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    min-height: 52px;
    padding-inline: 14px;
    border-top: 1px solid var(--line);
    font-size: 16px;
  }
  .row :global(.seg) {
    max-width: 100%;
    box-sizing: border-box;
    flex-wrap: wrap;
  }
  .row :global(.seg button) { flex: 1; }
  .play-section {
    flex-direction: column;
    align-items: stretch;
    gap: 8px;
    padding-block: 10px;
  }
  .play-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--inline-gap);
  }
  .play-section :global(.seg) {
    width: 100%;
    display: flex;
  }
  .play-section :global(.seg button) {
    flex: 1 1 auto;
    min-width: 0;
    padding-inline: 10px;
    font-size: var(--text-body);
  }
  .refresh-sheet {
    all: unset;
    box-sizing: border-box;
    flex: none;
    height: var(--action-height-sm);
    padding: 0 var(--control-padding);
    border-radius: var(--radius-pill);
    background: var(--field);
    color: var(--fg2);
    font-size: var(--text-caption);
    font-weight: 500;
    display: inline-flex;
    align-items: center;
    gap: 5px;
    white-space: nowrap;
    cursor: pointer;
  }
  .refresh-sheet:disabled { opacity: 0.6; cursor: default; }
  .refresh-sheet:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .refresh-sheet.spinning :global(svg) { animation: sheet-spin 0.75s linear infinite; }
  @keyframes sheet-spin { to { transform: rotate(360deg); } }
  @media (prefers-reduced-motion: reduce) {
    .refresh-sheet.spinning :global(svg) { animation: none; }
  }
  .cancel {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    justify-content: center;
    width: 100%;
    height: 52px;
    margin-top: 8px;
    border-radius: 26px;
    background: var(--field);
    font-size: 16px;
    font-weight: 500;
    cursor: pointer;
  }
  .si:focus-visible,
  .cancel:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }
  /* Landscape phones: dock on the right so the cover grid stays visible on the left. */
  @media (max-height: 540px) and (min-width: 540px) {
    .sheet {
      left: auto;
      right: 0;
      top: 0;
      bottom: 0;
      margin: 0;
      width: min(320px, calc(46vw + var(--safe-right)));
      max-width: none;
      max-height: none;
      height: 100%;
      display: flex;
      flex-direction: column;
      padding: max(10px, var(--safe-top)) max(12px, var(--safe-right)) max(12px, var(--safe-bottom)) 12px;
      border-radius: 20px 0 0 20px;
      border-left: 1px solid var(--line);
      box-shadow: -12px 0 36px rgba(0, 0, 0, 0.24);
    }
    .grab-area {
      display: none;
    }
    .head {
      padding: 4px 10px 2px;
    }
    .si {
      height: 40px;
      padding: 0 10px;
      border-radius: 10px;
      font-size: 14.5px;
    }
    .hint {
      padding: 2px 10px 8px;
      font-size: 12px;
    }
    .sheet > * { flex-shrink: 0; }
    .row {
      min-height: 44px;
      padding-inline: 10px;
      gap: 6px;
      font-size: 14.5px;
    }
    .cancel {
      height: 40px;
      margin-top: auto;
      border-radius: 20px;
      font-size: 14.5px;
    }
  }
  @media (prefers-reduced-motion: reduce) {
    .scrim,
    .sheet {
      animation: none;
    }
  }
</style>
