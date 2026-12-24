<script lang="ts">
  import { tick } from "svelte";
  import { t } from "../lib/i18n.svelte";
  import { introKey, pickIntro, SOURCES, type Intro } from "../lib/metadata";
  import Icon from "./Icon.svelte";

  // The story of the game on the main screen: a few lines, and all of it on request.
  let {
    intros,
    selected,
    onselect,
    ontoggle,
  }: {
    intros: readonly Intro[];
    selected?: string | undefined;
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
  let text = $state<HTMLElement>();
  let height = $state(0);
  let more = $state(false);
  let top = $state(0);
  /** How much text is still below. The fade at the edge is as deep, at most. */
  const rest = $derived(height > 0 && text ? Math.max(0, text.scrollHeight - text.clientHeight - top) : 0);

  $effect(() => {
    const _key = activeKey;
    const _text = intro.text;
    const _height = height;
    const isOpen = open;
    void [_key, _text, _height];
    void tick().then(() => {
      if (!text) return;
      if (!isOpen) more = text.clientHeight > 0 && text.scrollHeight > text.clientHeight + 2;
    });
  });

  function choose(item: Intro) {
    const key = introKey(item);
    if (key === activeKey) return;
    top = 0;
    text?.scrollTo({ top: 0 });
    onselect?.(key);
  }
</script>

<div class="intro" class:open>
  <p style:--rest="{rest}px" lang={intro.lang} bind:this={text} bind:clientHeight={height} onscroll={() => (top = text?.scrollTop ?? 0)}>{intro.text}</p>
  <div class="foot">
    {#if more || open}
      <button class="unfold" data-unfold aria-expanded={open} onclick={() => { open = !open; if (!open) text?.scrollTo({ top: 0 }); ontoggle?.(open); }}>
        {open ? t("收起") : t("展开全文")}<Icon name="chevron-down" size={12} stroke={1.8} />
      </button>
    {/if}
    {#if open && intros.length > 1}
      <span class="sources" role="group" aria-label={t("切换简介来源")}>
        {#each intros as item (introKey(item))}
          {@const key = introKey(item)}
          <button
            type="button"
            class="src"
            aria-pressed={key === activeKey}
            title={item.machine ? `${SOURCES[item.source].name} · ${t("机器翻译")}` : SOURCES[item.source].name}
            onclick={() => choose(item)}
          >{optionLabel(item)}</button>
        {/each}
      </span>
    {/if}
    <!-- Who wrote it matters once the whole text is there, not beside three lines of it. -->
    {#if intro.machine || open || !more}
      <span class="origin">
        {#if intro.machine}<span>{t("机器翻译")}</span>{/if}
        {#if open || !more}
          <a href={intro.url} target="_blank" rel="noreferrer" aria-label={t("简介来自 {0}", SOURCES[intro.source].name)}>{SOURCES[intro.source].name}</a>
          {#if intro.credit}<span class="credit" lang="en" title={intro.credit}>{intro.credit}</span>{/if}
        {/if}
      </span>
    {/if}
  </div>
</div>

<style>
  .intro {
    --line-height: 1.75em;
    display: flex;
    flex-direction: column;
    min-height: 0;
    max-width: 38em;
    font-size: clamp(14px, 1.9vh, 18px);
    margin-bottom: clamp(16px, 2.8vh, 28px);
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
    max-height: calc(3 * var(--line-height));
    overflow: hidden;
    text-wrap: pretty;
    /* No scrollbar: it would come up while the text unfolds and leave again,
       and push the lines about where it takes room. The fade tells of more. */
    scrollbar-width: none;
    mask-image: linear-gradient(#000 calc(100% - min(var(--rest), 1.8 * var(--line-height))), transparent);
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
  .sources {
    display: inline-flex;
    flex: none;
    align-items: center;
    gap: 2px;
    font-size: 12px;
  }
  .src {
    padding: 2px 7px;
    border-radius: 99px;
    color: var(--fg3);
    font-weight: 500;
    transition: background-color 0.15s ease, color 0.15s ease;
  }
  .src:hover {
    color: var(--fg);
    background: color-mix(in srgb, var(--float) 55%, transparent);
    text-decoration: none;
  }
  .src[aria-pressed="true"] {
    color: var(--fg);
    font-weight: 650;
    background: color-mix(in srgb, var(--float) 80%, transparent);
  }
  .origin { display: flex; min-width: 0; align-items: center; font-size: 12px; color: var(--fg3); white-space: nowrap; }
  .origin > * { flex: none; }
  .origin > * + *::before { content: "·"; display: inline-block; margin: 0 6px; }
  .origin .credit { flex: 0 1 auto; min-width: 0; overflow: hidden; text-overflow: ellipsis; }
  a:hover, .unfold:hover { text-decoration: underline; text-underline-offset: 3px; }
  button:focus-visible, a:focus-visible { outline: 2px solid var(--fg); outline-offset: 3px; }
  @media (prefers-reduced-motion: reduce) { p, .unfold :global(svg), .src { transition: none; } }
</style>
