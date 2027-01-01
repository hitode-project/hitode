<script lang="ts">
  import { fade, fly } from "svelte/transition";
  import { t } from "../lib/i18n.svelte";
  import Icon from "./Icon.svelte";
  import { nav } from "../lib/nav.svelte";
  import { device } from "../lib/device.svelte";
  import { appearance } from "../lib/prefs.svelte";
  import { selectSheet } from "../lib/select-sheet.svelte";
  import { motionMs } from "../lib/reduced-motion";

  // Uses a bottom sheet in portrait and an anchored popover in landscape / wide viewports.

  $effect(() => selectSheet.install());

  const open = $derived(selectSheet.open);
  const animate = $derived(!device.windowsNative || appearance.cardPanels);
  let vw = $state(typeof window === "undefined" ? 0 : window.innerWidth);
  let vh = $state(typeof window === "undefined" ? 0 : window.innerHeight);
  const popover = $derived(vh <= 540 && vw >= 540 || vw >= 700);

  const popoverStyle = $derived.by(() => {
    if (!open || !popover) return "";
    const rect = open.select.getBoundingClientRect();
    const wide = device.windowsNative && open.options.some(option => option.label.length > 18);
    const width = Math.round(Math.min(320, Math.max(wide ? 320 : 220, rect.width)));
    const margin = 12;
    const ideal = (open.title ? 30 : 0) + open.options.length * 40 + 14;
    if (rect.width === 0 && rect.height === 0) {
      return `width: ${width}px; left: 50%; top: 50%; transform: translate(-50%, -50%); max-height: calc(100% - max(var(--safe-top), 12px) - max(var(--safe-bottom), 12px));`;
    }
    // Right-align to the trigger when it sits on the right half of the screen
    // (as form rows and right-side drawers do), otherwise left-align.
    const preferLeft = rect.left + rect.width / 2 > vw / 2 ? rect.right - width : rect.left;
    const leftCss = `clamp(max(${margin}px, var(--safe-left)), ${Math.round(preferLeft)}px, calc(100% - max(${margin}px, var(--safe-right)) - ${width}px))`;
    const spaceBelow = vh - rect.bottom - margin;
    const spaceAbove = rect.top - margin;
    if (spaceBelow >= Math.min(ideal, 200) || (spaceBelow >= spaceAbove && spaceBelow >= 160)) {
      const top = Math.max(margin, Math.round(rect.bottom + 6));
      return `width: ${width}px; left: ${leftCss}; top: ${top}px; max-height: calc(100% - ${top}px - max(${margin}px, var(--safe-bottom))); transform-origin: top center;`;
    }
    if (spaceAbove >= Math.min(ideal, 200) || spaceAbove >= 160) {
      const bottom = Math.max(margin, Math.round(vh - rect.top + 6));
      return `width: ${width}px; left: ${leftCss}; bottom: ${bottom}px; max-height: calc(100% - ${bottom}px - max(${margin}px, var(--safe-top))); transform-origin: bottom center;`;
    }
    // Short landscape viewport with trigger near the vertical middle: align
    // vertically within the viewport so 6-8 options stay visible at once.
    const height = Math.min(ideal, Math.max(160, vh - margin * 2));
    const top = Math.round(Math.max(margin, Math.min(rect.top - 8, vh - margin - height)));
    return `width: ${width}px; left: ${leftCss}; top: ${top}px; max-height: calc(100% - max(${margin}px, var(--safe-top)) - max(${margin}px, var(--safe-bottom))); transform-origin: center;`;
  });

  $effect(() => {
    if (!open) return;
    return nav.onBack(() => {
      selectSheet.close();
      return true;
    });
  });

  let sheet = $state<HTMLElement>();
  $effect(() => {
    if (!open || !sheet) return;
    const current = sheet.querySelector<HTMLElement>(".si.on:not(:disabled)") ?? sheet.querySelector<HTMLElement>(".si:not(:disabled)");
    current?.scrollIntoView({ block: "center" });
    // A touch-opened sheet keeps focus on itself, so no focus ring shows
    // until the keyboard moves it.
    (open.keyboard && current ? current : sheet).focus({ preventScroll: true });
  });

  function onkeydown(e: KeyboardEvent) {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      selectSheet.close();
      return;
    }
    if (!sheet || !device.windowsNative || e.altKey || e.ctrlKey || e.metaKey) return;
    if (!["ArrowDown", "ArrowUp", "Home", "End", "Tab"].includes(e.key)) return;
    e.preventDefault();
    e.stopPropagation();
    const items = [...sheet.querySelectorAll<HTMLElement>("button:not(:disabled)")];
    if (!items.length) return;
    const current = items.findIndex(item => item === document.activeElement);
    const start = current >= 0 ? current : items.findIndex(item => item.matches(".on"));
    const step = e.key === "ArrowUp" || (e.key === "Tab" && e.shiftKey) ? -1 : 1;
    const next = e.key === "Home" ? 0 : e.key === "End" ? items.length - 1
      : (Math.max(start, 0) + step + items.length) % items.length;
    items[next]?.focus();
  }
</script>

<svelte:window bind:innerWidth={vw} bind:innerHeight={vh} />

{#if open}
  <div class="ss" class:pop={popover}>
    <button class="scrim" aria-label={t("关闭")} onclick={() => selectSheet.close()} transition:fade={{ duration: animate ? motionMs("fast") : 0 }}></button>
    <div
      class="sheet"
      class:popover
      style={popoverStyle}
      role="dialog"
      aria-modal="true"
      aria-label={open.title || t("选择")}
      tabindex="-1"
      bind:this={sheet}
      {onkeydown}
      transition:fly={{ y: popover ? -6 : 240, duration: animate ? motionMs(popover ? "fast" : "medium") : 0 }}
    >
      {#if open.title}<div class="name">{open.title}</div>{/if}
      <div role="listbox" aria-label={open.title || t("选择")} class="items">
        {#each open.options as option, i (i)}
          <button
            class="si"
            class:on={option.value === open.value}
            role="option"
            aria-selected={option.value === open.value}
            disabled={option.disabled}
            onclick={() => selectSheet.pick(option.value)}
          >
            <span class="label">{option.label}</span>
            <span class="ck"><Icon name="check" size={popover ? 16 : 20} stroke={1.7} /></span>
          </button>
        {/each}
      </div>
      {#if !popover}
        <button class="cancel" onclick={() => selectSheet.close()}>{t("取消")}</button>
      {/if}
    </div>
  </div>
{/if}

<style>
  .ss {
    display: contents;
  }
  .scrim {
    all: unset;
    position: fixed;
    inset: 0;
    z-index: 1000;
    background: var(--scrim);
  }
  .ss.pop .scrim {
    background: var(--scrim-soft);
  }
  .sheet {
    position: fixed;
    left: 0;
    right: 0;
    bottom: 0;
    z-index: 1001;
    box-sizing: border-box;
    max-width: 480px;
    margin: 0 auto;
    max-height: min(70%, calc(100% - var(--safe-top) - 8px));
    display: flex;
    flex-direction: column;
    padding: 12px max(10px, var(--safe-right)) max(var(--safe-bottom), 16px) max(10px, var(--safe-left));
    border-radius: 22px 22px 0 0;
    background: var(--sheet);
    color: var(--fg);
    box-shadow: 0 -10px 40px rgba(0, 0, 0, 0.25);
    outline: none;
  }
  .sheet.popover {
    right: auto;
    bottom: auto;
    max-width: none;
    margin: 0;
    padding: var(--menu-padding);
    border-radius: var(--radius-control);
    border: 1px solid var(--line);
    box-shadow: 0 16px 44px rgba(0, 0, 0, 0.26), 0 2px 8px rgba(0, 0, 0, 0.12);
  }
  @keyframes up {
    from {
      transform: translateY(100%);
    }
    to {
      transform: none;
    }
  }
  @keyframes pop {
    from {
      opacity: 0;
      transform: scale(0.96);
    }
    to {
      opacity: 1;
      transform: none;
    }
  }
  @keyframes fade {
    from {
      opacity: 0;
    }
    to {
      opacity: 1;
    }
  }
  .name {
    flex: 0 0 auto;
    display: -webkit-box;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    text-align: center;
    line-height: 18px;
    margin: 8px 14px;
    font-size: 13px;
    color: var(--fg3);
    overflow-wrap: anywhere;
    overflow: hidden;
  }
  .popover .name {
    margin: 5px 10px;
    text-align: start;
    font-size: 12px;
  }
  .items {
    flex: 1 1 auto;
    min-height: 0;
    overflow: auto;
    scrollbar-width: none;
    display: flex;
    flex-direction: column;
  }
  .items::-webkit-scrollbar {
    display: none;
  }
  .si {
    all: unset;
    box-sizing: border-box;
    flex: 0 0 auto;
    display: flex;
    align-items: center;
    gap: 14px;
    width: 100%;
    min-height: 50px;
    padding: 0 14px;
    border-radius: 12px;
    font-size: 16px;
    color: var(--fg);
    cursor: pointer;
  }
  .popover .si {
    min-height: 40px;
    gap: 10px;
    padding: 0 10px;
    border-radius: 9px;
    font-size: var(--text-lead);
  }
  .si.on,
  .si:active:not(:disabled) {
    background: var(--press);
  }
  @media (hover: hover) {
    .si:hover:not(:disabled, .on) { background: var(--hover); }
  }
  .si:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }
  .si:disabled {
    color: var(--fg3);
    cursor: default;
  }
  .si.on {
    font-weight: 500;
  }
  .label {
    flex: 1 1 auto;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  :global([data-platform="windows"]) .label {
    white-space: normal;
    overflow-wrap: anywhere;
    padding-block: var(--label-gap);
  }
  .ck {
    flex: 0 0 auto;
    display: grid;
    color: var(--accent);
    opacity: 0;
  }
  .si.on .ck {
    opacity: 1;
  }
  .cancel {
    all: unset;
    box-sizing: border-box;
    flex: 0 0 auto;
    display: flex;
    align-items: center;
    justify-content: center;
    width: 100%;
    height: 50px;
    margin-top: 8px;
    border-radius: 25px;
    background: var(--field);
    font-size: 16px;
    cursor: pointer;
  }
  .cancel:active {
    background: var(--press);
  }
  @media (prefers-reduced-motion: reduce) {
    .scrim,
    .sheet {
      animation: none;
    }
  }
  .cancel:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
</style>
