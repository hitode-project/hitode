<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { SOURCES, type Intro } from "../lib/metadata";
  import Icon from "./Icon.svelte";

  // The story of the game on the main screen: a few lines, and all of it on request.
  let { intro, ontoggle }: { intro: Intro; ontoggle?: (open: boolean) => void } = $props();

  let open = $state(false);
  let text = $state<HTMLElement>();
  let height = $state(0);
  /** Whether the short form hides anything. */
  const long = $derived(height > 0 && !!text && text.scrollHeight > text.clientHeight + 2);
  let more = $state(false);
  let top = $state(0);
  /** How much text is still below. The fade at the edge is as deep, at most. */
  const rest = $derived(height > 0 && text ? Math.max(0, text.scrollHeight - text.clientHeight - top) : 0);
  $effect(() => {
    if (!open) more = long;
  });
</script>

<div class="intro" class:open>
  <p style:--rest="{rest}px" lang={intro.lang} bind:this={text} bind:clientHeight={height} onscroll={() => (top = text?.scrollTop ?? 0)}>{intro.text}</p>
  <div class="foot">
    {#if more || open}
      <button data-unfold aria-expanded={open} onclick={() => { open = !open; if (!open) text?.scrollTo({ top: 0 }); ontoggle?.(open); }}>
        {open ? t("收起") : t("展开全文")}<Icon name="chevron-down" size={12} stroke={1.8} />
      </button>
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
    gap: 14px;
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
  button { display: flex; flex: none; align-items: center; gap: 4px; font-weight: 650; }
  button :global(svg) { transition: transform var(--motion-panel) var(--ease-glide); }
  .open button :global(svg) { transform: rotate(180deg); }
  .origin { display: flex; min-width: 0; align-items: center; font-size: 12px; color: var(--fg3); white-space: nowrap; }
  .origin > * { flex: none; }
  .origin > * + *::before { content: "·"; display: inline-block; margin: 0 6px; }
  .origin .credit { flex: 0 1 auto; min-width: 0; overflow: hidden; text-overflow: ellipsis; }
  a:hover, button:hover { text-decoration: underline; text-underline-offset: 3px; }
  button:focus-visible, a:focus-visible { outline: 2px solid var(--fg); outline-offset: 3px; }
  @media (prefers-reduced-motion: reduce) { p, button :global(svg) { transition: none; } }
</style>
