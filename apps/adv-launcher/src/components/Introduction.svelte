<script lang="ts">
  import { tick } from "svelte";
  import { fly } from "svelte/transition";
  import { t } from "../lib/i18n.svelte";
  import { introKey, pickIntro, SOURCES, type Intro } from "../lib/metadata";
  import { nav } from "../lib/nav.svelte";
  import { motionMs } from "../lib/reduced-motion";
  import Icon from "./Icon.svelte";
  import Portal from "./Portal.svelte";

  // The story of the game on the main screen: a few lines, and all of it on request.
  let {
    intros,
    selected,
    compact = false,
    onselect,
    ontoggle,
  }: {
    intros: readonly Intro[];
    selected?: string | undefined;
    compact?: boolean;
    onselect?: (key: string) => void;
    ontoggle?: (open: boolean) => void;
  } = $props();

  const intro = $derived(pickIntro(intros, selected) ?? intros[0]!);
  const activeKey = $derived(introKey(intro));
  const counts = $derived.by(() => {
    const map = new Map<string, number>();
    for (const item of intros) map.set(item.source, (map.get(item.source) ?? 0) + 1);
    return map;
  });

  function langTag(lang: string): string {
    const base = lang.toLowerCase();
    if (base.startsWith("zh")) return "中";
    if (base.startsWith("ja")) return "日";
    if (base.startsWith("en")) return "EN";
    return lang.toUpperCase();
  }

  function optionLabel(item: Intro): string {
    const name = SOURCES[item.source].name;
    return (counts.get(item.source) ?? 0) > 1 ? `${name} ${langTag(item.lang)}` : name;
  }

  let open = $state(false);
  let menuOpen = $state(false);
  let flipUp = $state(false);
  let menuPos = $state({ left: 0, top: 0, bottom: 0 });
  let sourceWrap = $state<HTMLElement>();
  let triggerBtn = $state<HTMLButtonElement>();
  let menuEl = $state<HTMLElement>();
  let text = $state<HTMLElement>();
  let width = $state(0);
  let height = $state(0);
  let more = $state(false);
  let top = $state(0);
  /** How much text is still below. The fade at the edge is as deep, at most. */
  const rest = $derived(width >= 0 && height > 0 && text ? Math.max(0, text.scrollHeight - text.clientHeight - top) : 0);

  $effect(() => {
    const _key = activeKey;
    const _text = intro.text;
    const _width = width;
    const _height = height;
    const _compact = compact;
    const isOpen = open;
    void [_key, _text, _width, _height, _compact];
    void tick().then(() => {
      if (!text) return;
      if (!isOpen) more = text.clientHeight > 0 && text.scrollHeight > text.clientHeight + 2;
    });
  });

  function placeMenu() {
    if (!sourceWrap) return;
    const rect = sourceWrap.getBoundingClientRect();
    const pad = 10;
    const menuW = menuEl?.offsetWidth || 168;
    const menuH = menuEl?.offsetHeight || 196;
    const left = Math.max(pad, Math.min(Math.round(rect.left), window.innerWidth - menuW - pad));
    flipUp = window.innerHeight - rect.bottom < menuH + 12 && rect.top > window.innerHeight - rect.bottom;
    menuPos = {
      left,
      top: Math.max(pad, Math.round(rect.bottom + 6)),
      bottom: Math.max(pad, Math.round(window.innerHeight - rect.top + 6)),
    };
  }

  function closeMenu(restoreFocus = false) {
    if (!menuOpen) return;
    menuOpen = false;
    if (restoreFocus) {
      void tick().then(() => triggerBtn?.focus({ preventScroll: true }));
    }
  }

  function toggleMenu() {
    if (menuOpen) {
      closeMenu(true);
      return;
    }
    placeMenu();
    menuOpen = true;
    void tick().then(() => {
      placeMenu();
      const target =
        menuEl?.querySelector<HTMLElement>('[role="menuitemradio"][aria-checked="true"]') ??
        menuEl?.querySelector<HTMLElement>('[role="menuitemradio"], [role="menuitem"]');
      target?.focus({ preventScroll: true });
    });
  }

  $effect(() => {
    if (!menuOpen) return;
    const onAncestorScroll = (e: Event) => {
      if (e.target instanceof Node && menuEl?.contains(e.target)) return;
      closeMenu(false);
    };
    window.addEventListener("scroll", onAncestorScroll, true);
    const offBack = nav.onBack(() => {
      closeMenu(true);
      return true;
    }, () => menuEl ?? null);
    return () => {
      window.removeEventListener("scroll", onAncestorScroll, true);
      offBack();
    };
  });

  $effect(() => {
    if (!menuOpen || !menuEl) return;
    placeMenu();
  });

  function choose(item: Intro) {
    const key = introKey(item);
    closeMenu(true);
    if (key === activeKey) return;
    top = 0;
    text?.scrollTo({ top: 0 });
    onselect?.(key);
  }

  function windowPointerDown(e: PointerEvent) {
    if (!menuOpen) return;
    if (e.target instanceof Node && (sourceWrap?.contains(e.target) || menuEl?.contains(e.target))) return;
    closeMenu(false);
  }

  function windowKeyDown(e: KeyboardEvent) {
    if (!menuOpen) return;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      closeMenu(true);
      return;
    }
    if (e.key === "Tab") {
      e.preventDefault();
      closeMenu(true);
      return;
    }
    const items = Array.from(menuEl?.querySelectorAll<HTMLElement>('[role="menuitemradio"], [role="menuitem"]') ?? []);
    if (!items.length) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp" || e.key === "Home" || e.key === "End") {
      e.preventDefault();
      e.stopPropagation();
      const idx = items.indexOf(document.activeElement as HTMLElement);
      let next = 0;
      if (e.key === "Home") next = 0;
      else if (e.key === "End") next = items.length - 1;
      else if (idx < 0) next = e.key === "ArrowUp" ? items.length - 1 : 0;
      else next = (idx + (e.key === "ArrowDown" ? 1 : -1) + items.length) % items.length;
      items[next]?.focus({ preventScroll: true });
    } else if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
      e.preventDefault();
      e.stopPropagation();
    }
  }
</script>

<svelte:window
  onpointerdown={windowPointerDown}
  onkeydown={windowKeyDown}
  onresize={() => { if (menuOpen) placeMenu(); }}
/>

<div class="intro" class:open class:compact>
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <p
    style:--rest="{rest}px"
    lang={intro.lang}
    tabindex={open ? 0 : undefined}
    role={open ? "region" : undefined}
    aria-label={open ? t("简介来自 {0}", SOURCES[intro.source].name) : undefined}
    bind:this={text}
    bind:clientWidth={width}
    bind:clientHeight={height}
    onscroll={() => {
      top = text?.scrollTop ?? 0;
      if (menuOpen) closeMenu(false);
    }}
  >{intro.text}</p>
  <div class="foot">
    {#if more || open}
      <button class="unfold" data-unfold aria-expanded={open} onclick={() => { open = !open; closeMenu(false); if (!open) text?.scrollTo({ top: 0 }); ontoggle?.(open); }}>
        {open ? t("收起") : t("展开全文")}<Icon name="chevron-down" size={12} stroke={1.8} />
      </button>
    {/if}
    {#if intros.length > 1}
      <div class="source-wrap" bind:this={sourceWrap}>
        <button
          bind:this={triggerBtn}
          type="button"
          class="source-pick"
          class:active={menuOpen}
          aria-haspopup="menu"
          aria-expanded={menuOpen}
          aria-label={t("切换简介来源")}
          title={t("切换简介来源")}
          onclick={toggleMenu}
        >
          <span>{optionLabel(intro)}</span>
          <Icon name="chevron-down" size={10} stroke={1.8} />
        </button>
      </div>
      {#if menuOpen}
        <Portal>
          <div
            class="intro-source-menu"
            bind:this={menuEl}
            style:left="{menuPos.left}px"
            style:top={flipUp ? "auto" : `${menuPos.top}px`}
            style:bottom={flipUp ? `${menuPos.bottom}px` : "auto"}
            role="menu"
            aria-label={t("切换简介来源")}
            transition:fly={{ y: flipUp ? 4 : -4, duration: motionMs("fast") }}
          >
            {#each intros as item (introKey(item))}
              {@const key = introKey(item)}
              {@const active = key === activeKey}
              <button
                type="button"
                class="source-item"
                class:on={active}
                role="menuitemradio"
                aria-checked={active}
                onclick={() => choose(item)}
              >
                <span>{optionLabel(item)}</span>
                <span class="mark" class:on={active}><Icon name="check" size={12} stroke={1.9} /></span>
              </button>
            {/each}
            <div class="source-sep" role="separator"></div>
            <a
              class="source-ext"
              role="menuitem"
              href={intro.url}
              target="_blank"
              rel="noreferrer"
              onclick={() => closeMenu(false)}
            >
              <span>{t("简介来自 {0}", SOURCES[intro.source].name)}</span>
              <span aria-hidden="true">↗</span>
            </a>
          </div>
        </Portal>
      {/if}
      {#if open && intro.credit}
        <span class="origin"><span class="credit" lang="en" title={intro.credit}>{intro.credit}</span></span>
      {/if}
    {:else if open || !more}
      <span class="origin">
        <a href={intro.url} target="_blank" rel="noreferrer" aria-label={t("简介来自 {0}", SOURCES[intro.source].name)}>{SOURCES[intro.source].name}</a>
        {#if intro.credit}<span class="credit" lang="en" title={intro.credit}>{intro.credit}</span>{/if}
      </span>
    {/if}
  </div>
</div>

<style>
  .intro {
    --line-height: 1.75em;
    --lines: 3;
    display: flex;
    flex-direction: column;
    min-height: 0;
    max-width: 38em;
    font-size: clamp(14px, 1.9vh, 18px);
    margin-bottom: clamp(16px, 2.8vh, 28px);
  }
  .intro.compact {
    --lines: 2;
    font-size: 13px;
    margin-bottom: 12px;
  }
  /* Comes in just after the title. */
  @media (prefers-reduced-motion: no-preference) {
    .intro { animation: come 0.4s var(--ease-glide) calc(var(--duration, 0ms) * 0.38 + 50ms) both; }
  }
  @keyframes come { from { opacity: 0; transform: translateY(14px); } }
  p {
    flex: 0 1 auto;
    margin: 0;
    line-height: var(--line-height);
    max-height: calc(var(--lines) * var(--line-height));
    overflow: hidden;
    text-wrap: pretty;
    /* No scrollbar: it would come up while the text unfolds and leave again,
       and push the lines about where it takes room. The fade tells of more. */
    scrollbar-width: none;
    mask-image: linear-gradient(#000 calc(100% - min(var(--rest), 0.95 * var(--line-height))), transparent);
    transition: max-height var(--motion-panel) var(--ease-glide);
  }
  p::-webkit-scrollbar { display: none; }
  .open p {
    max-height: 38vh;
    /* Paragraphs only here: a gap would waste one of the few lines. */
    white-space: pre-line;
    overflow: auto;
    overscroll-behavior: contain;
    user-select: text;
  }
  .foot {
    flex: none;
    display: flex;
    flex-wrap: wrap;
    gap: 6px 12px;
    align-items: center;
    min-height: 26px;
    margin-top: 6px;
    font-size: 13px;
  }
  button, a {
    font: inherit;
    padding: 4px 0;
    border: 0;
    border-radius: 4px;
    background: none;
    color: inherit;
    cursor: pointer;
    text-decoration: none;
  }
  .unfold { display: flex; flex: none; align-items: center; gap: 4px; font-weight: 650; }
  .unfold :global(svg) { transition: transform var(--motion-panel) var(--ease-glide); }
  .open .unfold :global(svg) { transform: rotate(180deg); }
  .source-wrap {
    position: relative;
    display: inline-flex;
    align-items: center;
    flex: none;
  }
  .source-pick {
    display: inline-flex;
    align-items: center;
    gap: 3px;
    padding: 2px 5px;
    margin-left: -3px;
    border-radius: 6px;
    font-size: 12px;
    font-weight: 500;
    color: var(--fg3);
    opacity: 0.78;
    transition: opacity 0.15s ease, color 0.15s ease, background-color 0.15s ease;
  }
  .source-pick:hover,
  .source-pick.active {
    opacity: 1;
    color: var(--fg);
    background: color-mix(in srgb, var(--float, var(--hover)) 50%, transparent);
  }
  .source-pick :global(svg) {
    transition: transform var(--motion-fast) var(--ease-glide);
  }
  .source-pick.active :global(svg) {
    transform: rotate(180deg);
  }
  .intro-source-menu {
    position: fixed;
    z-index: var(--z-popover, 60);
    min-width: 156px;
    max-height: min(280px, calc(100dvh - 24px));
    overflow-y: auto;
    overscroll-behavior: contain;
    padding: var(--menu-padding, 6px);
    border-radius: min(16px, var(--menu-radius, 14px));
    background: var(--menu-bg, var(--pop));
    color: var(--fg);
    box-shadow: var(--menu-shadow, var(--popover-shadow));
    display: flex;
    flex-direction: column;
    gap: 1px;
  }
  .source-item,
  .source-ext {
    all: unset;
    box-sizing: border-box;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    width: 100%;
    padding: 6px 10px;
    border-radius: 8px;
    font-family: var(--font-ui);
    font-size: 12.5px;
    font-weight: 500;
    color: var(--fg2);
    white-space: nowrap;
    cursor: pointer;
  }
  .source-item.on {
    color: var(--fg);
    font-weight: 650;
  }
  .source-item:hover,
  .source-ext:hover {
    color: var(--fg);
    background: var(--hover);
    text-decoration: none;
  }
  .source-item:focus-visible,
  .source-ext:focus-visible {
    background: var(--hover);
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }
  .source-ext {
    font-size: 12px;
    color: var(--fg3);
  }
  .mark {
    display: inline-flex;
    color: var(--accent);
    opacity: 0;
  }
  .mark.on {
    opacity: 1;
  }
  .source-sep {
    height: 1px;
    background: var(--line);
    margin: 4px 5px;
  }
  .origin { display: flex; min-width: 0; align-items: center; font-size: 12px; color: var(--fg3); white-space: nowrap; }
  .origin > * { flex: none; }
  .origin > * + *::before { content: "·"; display: inline-block; margin: 0 6px; }
  .origin .credit { flex: 0 1 auto; min-width: 0; overflow: hidden; text-overflow: ellipsis; }
  a:hover, .unfold:hover { text-decoration: underline; text-underline-offset: 3px; }
  button:focus-visible, a:focus-visible { outline: 2px solid var(--fg); outline-offset: 3px; }
  @media (prefers-reduced-motion: reduce) { p, .unfold :global(svg), .source-pick, .source-pick :global(svg) { transition: none; } }
</style>
