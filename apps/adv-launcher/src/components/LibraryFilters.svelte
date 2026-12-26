<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { LIBRARY_FILTERS, library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { segGlide } from "../lib/seg-glide";
  import type { LibraryFilter } from "../lib/types";
  import Icon from "./Icon.svelte";

  let { filter, variant, count = 0 }: {
    filter: LibraryFilter | undefined;
    variant: "rail" | "list" | "dock" | "chips" | "gallery";
    count?: number;
  } = $props();

  const vertical = $derived(variant === "list" || variant === "rail");
  const sliding = $derived(variant === "dock" || variant === "rail");
  function select(filter: LibraryFilter) {
    if (vertical) nav.home(filter);
    else nav.replace({ name: "library", filter });
  }
  const index = $derived(LIBRARY_FILTERS.findIndex((item) => item.filter === filter));
</script>

<div class="filters" {@attach variant === "gallery" && segGlide} class:gallery={variant === "gallery"} class:vertical class:sliding style:--count={LIBRARY_FILTERS.length} style:--index={Math.max(0, index)}>
  {#if sliding && index >= 0}
    <span class="indicator" aria-hidden="true"></span>
  {/if}
  {#each LIBRARY_FILTERS as item (item.filter)}
    {@const selected = item.filter === filter}
    {@const total = vertical ? library.count(item.filter) : null}
    <button class={variant === "chips" ? "chip" : "nav"} class:on={selected}
      aria-label={total !== null ? t(item.label) + " " + total : t(item.label)}
      aria-current={vertical && selected ? "page" : undefined}
      aria-pressed={vertical ? undefined : selected}
      title={t(item.label)} onclick={() => select(item.filter)}>
      {#if variant === "chips"}
        {t(item.short)}{selected ? " " + count : ""}
      {:else}
        <Icon name={item.icon} size={vertical ? 16 : 18} />
        <span>{t(sliding || variant === "gallery" ? item.short : item.label)}</span>
        {#if variant === "list"}<span class="n">{total}</span>{/if}
      {/if}
    </button>
  {/each}
</div>

<style>
  .filters { display: contents; }
  .sliding {
    --gap: 4px;
    --offset: calc(var(--index) * (100% + var(--gap)));
    display: grid;
    grid-template-columns: repeat(var(--count), minmax(0, 1fr));
    gap: var(--gap);
    position: relative;
    flex: 1;
    min-width: 0;
  }
  .sliding.vertical {
    flex: none;
    grid-template-columns: 1fr;
    grid-template-rows: repeat(var(--count), 1fr);
  }
  /* The indicator occupies the first grid cell and travels in whole cell steps. */
  .indicator {
    position: absolute;
    grid-area: 1 / 1 / 2 / 2;
    inset: 0;
    border-radius: var(--nav-radius);
    background: var(--accent-fill);
    box-shadow: 0 4px 12px -4px color-mix(in srgb, var(--accent-fill) 55%, transparent);
    transform: translate3d(var(--offset), 0, 0);
    pointer-events: none;
  }
  .vertical .indicator { transform: translate3d(0, var(--offset), 0); }
  .sliding .nav {
    position: relative;
    min-width: 0;
    padding: 0;
  }
  .sliding:not(.vertical) .nav { white-space: nowrap; }
  :global(:root) .sliding .nav.on { background: transparent; box-shadow: none; }
  @media (prefers-reduced-motion: no-preference) {
    .indicator { transition: transform var(--motion-medium) var(--ease-glide); }
    .sliding .nav.on { transition-delay: .04s; }
  }
  @container (max-width: 292px) {
    .sliding:not(.vertical):lang(en) .nav span { display: none; }
  }
  @container (max-width: 208px) {
    .sliding:not(.vertical) .nav span { display: none; }
  }
  .filters.gallery { display: flex; isolation: isolate; gap: clamp(5px, 1vw, 12px); }
  .gallery .nav {
    all: unset; position: relative; cursor: pointer; display: inline-flex; align-items: center; justify-content: center;
    gap: 6px; padding-inline: clamp(10px,1.6vw,24px); height: var(--tool-height, 46px);
    border-radius: 99px; font-size: 15px; font-weight: 600; white-space: nowrap;
    transition: background-color var(--motion-medium) ease, color var(--motion-medium) ease, box-shadow var(--motion-medium) ease, transform var(--motion-base) var(--ease-glide);
  }
  .gallery .nav.on { color: var(--on-accent); }
  .gallery .nav.on::before { content: ""; position: absolute; inset: 0; z-index: -1; border-radius: inherit; background: var(--accent-fill); }
  @media (prefers-reduced-motion: reduce) {
    .gallery .nav { transition: none; }
  }
  .gallery .nav:focus-visible { outline: 2px solid var(--accent); outline-offset: 3px; }
  @media(max-width: 670px) {
    .filters.gallery { width: 100%; }
    .gallery .nav { flex: 1; min-width: 0; padding: 0 2px; font-size: 13px; gap: 3px; }
    .gallery .nav :global(svg) { width: 14px; }
  }
  @media(max-width: 365px) {
    .gallery .nav { flex-basis: auto; }
    .gallery .nav :global(svg) { display: none; }
  }
</style>
