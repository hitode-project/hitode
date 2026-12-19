<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { LIBRARY_FILTERS, library } from "../lib/library.svelte";
  import type { LibraryFilter } from "../lib/types";
  import Icon from "./Icon.svelte";

  let { filter, vertical = false, onselect }: {
    filter: LibraryFilter | undefined;
    vertical?: boolean;
    onselect: (filter: LibraryFilter) => void;
  } = $props();
  const index = $derived(LIBRARY_FILTERS.findIndex((item) => item.filter === filter));
</script>

<div class="filters" class:vertical style:--count={LIBRARY_FILTERS.length} style:--index={Math.max(0, index)}>
  {#if index >= 0}
    <span class="indicator" aria-hidden="true"></span>
  {/if}
  {#each LIBRARY_FILTERS as item (item.filter)}
    {@const selected = item.filter === filter}
    <button class="nav" class:on={selected}
      aria-label={vertical ? t(item.label) + " " + library.count(item.filter) : t(item.label)}
      aria-current={vertical && selected ? "page" : undefined}
      aria-pressed={vertical ? undefined : selected}
      title={t(item.label)} onclick={() => onselect(item.filter)}>
      <Icon name={item.icon} size={vertical ? 16 : 18} />
      <span>{t(item.short)}</span>
    </button>
  {/each}
</div>

<style>
  .filters {
    --gap: 4px;
    --offset: calc(var(--index) * (100% + var(--gap)));
    display: grid;
    grid-template-columns: repeat(var(--count), minmax(0, 1fr));
    gap: var(--gap);
    position: relative;
    flex: 1;
    min-width: 0;
  }
  .filters.vertical {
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
    transform: translateX(var(--offset));
    pointer-events: none;
  }
  .vertical .indicator { transform: translateY(var(--offset)); }
  .filters .nav {
    position: relative;
    min-width: 0;
    padding: 0;
  }
  .filters:not(.vertical) .nav { white-space: nowrap; }
  :global(:root[data-layout="floating"]) .filters .nav.on { background: transparent; }
  @media (prefers-reduced-motion: no-preference) {
    .indicator { transition: transform .28s cubic-bezier(.32, 0, .2, 1); }
    .filters .nav.on { transition-delay: .07s; }
  }
  @container (max-width: 292px) {
    .filters:not(.vertical):lang(en) .nav span { display: none; }
  }
  @container (max-width: 208px) {
    .filters:not(.vertical) .nav span { display: none; }
  }
</style>
