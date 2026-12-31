<script lang="ts">
  import { tick, untrack } from "svelte";
  import { fade } from "svelte/transition";
  import { permissionBlocked } from "../lib/android-access.svelte";
  import { cardDrag } from "../lib/card-drag";
  import type { CardSize } from "../lib/card-size.svelte";
  import { device } from "../lib/device.svelte";
  import { t } from "../lib/i18n.svelte";
  import { library } from "../lib/library.svelte";
  import { nav } from "../lib/nav.svelte";
  import { appearance, prefs, savePrefs } from "../lib/prefs.svelte";
  import { motionMs, reduced } from "../lib/reduced-motion";
  import { arrive, fadeOnFilter, measure, play } from "../lib/reflow";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import type { Game, LibraryFilter } from "../lib/types";
  import LibraryCard from "./LibraryCard.svelte";

  let {
    size, items, filter, query, preview = $bindable(), phone = false, selected = null, minimized = false,
    onpick, onhold, onselect, oncontext,
  }: {
    size: CardSize;
    items: Game[];
    filter: LibraryFilter;
    query: string;
    preview: string[] | null;
    phone?: boolean;
    selected?: string | null;
    minimized?: boolean;
    onpick: (game: Game) => void;
    onhold: (id: string) => void;
    onselect?: (id: string) => void;
    oncontext?: (event: MouseEvent, game: Game) => void;
  } = $props();

  let moved = $state("");

  $effect(() => {
    const owner = size;
    const grid = owner.grid;
    const count = items.length;
    if (grid && count) return () => owner.cancelPinch();
  });

  // While the user types in the search field, the cards that stay glide to
  // their new places and those that come back fade in.
  let searched = untrack(() => query);
  $effect.pre(() => {
    if (query === searched) return;
    searched = query;
    const grid = untrack(() => size.grid);
    if (!grid || reduced.current) return;
    const before = measure(grid);
    void tick().then(() => {
      play(grid, before);
      arrive(grid, before);
    });
  });
</script>

<span class="sr" aria-live="polite">{moved}</span>
<div class="grid-flow" use:fadeOnFilter={{ filter, axis: phone || appearance.gallery ? "x" : "y" }}>
  {#if items.length === 0}
    <div class="none" class:phone in:fade={{ duration: motionMs("base") }}>
      <span>{t("没有匹配的游戏")}</span>
      {#if prefs.libraryPlayability !== "all"}
        <div class="none-acts">
          <button
            type="button"
            class="quiet"
            onclick={() => {
              prefs.libraryPlayability = "all";
              savePrefs();
            }}
          >{t("显示全部")}</button>
          <button
            type="button"
            class="quiet"
            disabled={library.refreshing}
            onclick={() => void library.refreshAvailability()}
          >{t("刷新状态")}</button>
        </div>
      {/if}
    </div>
  {/if}
  <div
    class="grid" class:phone class:covers-only={prefs.cardText === "hidden"}
    style:grid-template-columns={size.template}
    style:--cover-height={size.height}
    style:--grid-gap={size.gap + "px"}
    bind:this={size.grid}
    bind:clientWidth={size.width}
    use:cardDrag={{
      scroller: size.scroller,
      movable: !query.trim(),
      selected,
      onhold: device.touch ? onhold : null,
      onpreview: (ids) => (preview = ids),
      onmove: (ids, id) => {
        library.move(ids, id);
        onselect?.(id);
        moved = t("已移到第 {0} 位", ids.indexOf(id) + 1);
      },
    }}
  >
    {#each items as game, i (game.id)}
      {@const blocked = permissionBlocked(game)}
      <LibraryCard {game} {size} {phone} {blocked} lazy={i >= 24} windowed={phone || items.length > 60} selected={!minimized && selected === game.id}
        onfocus={() => { if (spatialNav.active) onselect?.(game.id); }}
        onclick={() => onpick(game)}
        oncontextmenu={oncontext ? (event) => oncontext?.(event, game) : undefined}
        ondblclick={phone || !device.canLaunch ? undefined : () => game.offline === null && !blocked && nav.go({ name: "launch", gameId: game.id })}
      />
    {/each}
  </div>
</div>

<style>
  .grid {
    grid-auto-flow: row dense;
    position: relative;
    display: grid;
    column-gap: var(--grid-gap);
    row-gap: 14px;
  }
  .grid:not(.phone).covers-only, :global([data-layout="floating"]) .grid:not(.phone) { row-gap: var(--grid-gap); }
  .none {
    padding: 48px 0;
    text-align: center;
    font-size: 13px;
    color: var(--fg3);
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 12px;
  }
  .none-acts {
    display: inline-flex;
    align-items: center;
    gap: 8px;
  }
  .none.phone { font-size: 14px; }
</style>
