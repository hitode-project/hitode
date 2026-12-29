<script lang="ts">
  import { badgeIcon, badgeText } from "../lib/cover-badge-text";
  import type { Corner } from "../lib/cover-badges";
  import { prefs } from "../lib/prefs.svelte";
  import type { Game } from "../lib/types";
  import Icon from "./Icon.svelte";

  let { game, small = false, bottom = true }: {
    game: Game;
    small?: boolean;
    /** False while a status such as "disconnected" stands at the bottom. */
    bottom?: boolean;
  } = $props();
</script>

{#snippet badge(corner: Corner)}
  {@const kind = prefs.coverBadges[corner]}
  {@const text = badgeText(kind, game)}
  {@const icon = badgeIcon(kind, game)}
  {#if text}
    <span class="corner-tag cover-tag" class:icon class:filled={kind === "favorite"} class:end={corner.endsWith("Right")}>
      {#if icon}<Icon name={icon} size={small ? 11 : 13} stroke={1.5} />{:else}{text}{/if}
    </span>
  {/if}
{/snippet}

<!-- The card's own label says the same (withBadges). -->
<span class="badges" class:small aria-hidden="true">
  <span class="line">{@render badge("topLeft")}{@render badge("topRight")}</span>
  {#if bottom}<span class="line">{@render badge("bottomLeft")}{@render badge("bottomRight")}</span>{/if}
</span>

<style>
  .badges {
    position: absolute;
    inset: 6px;
    display: flex;
    flex-direction: column;
    justify-content: space-between;
    pointer-events: none;
    transition: opacity 0.18s ease;
  }
  .line { display: flex; align-items: center; gap: 4px; }
  .corner-tag {
    min-width: 0;
    box-sizing: border-box;
    padding: 3px 8px;
    border-radius: 999px;
    font-size: 11px;
    line-height: 14px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .end { margin-left: auto; }
  .icon { flex: none; display: grid; place-items: center; width: 22px; height: 22px; padding: 0; }
  .filled :global(svg) { fill: currentColor; }
  .small { inset: 4px; }
  .small .corner-tag { padding: 2px 6px; font-size: 10px; line-height: 13px; }
  .small .icon { width: 18px; height: 18px; padding: 0; }
  /* A pinch scales the cards whole; labels return at their size (LibraryCard). */
  :global(.grid.pinching) .badges { opacity: 0; transition-duration: 0.08s; }
  @media (prefers-reduced-motion: reduce) {
    .badges { transition: none; }
  }
</style>
