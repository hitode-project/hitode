<script lang="ts">
  import { GLYPH_STYLES, type GamepadButtonId, type GamepadStyle } from "../lib/gamepad";

  /**
   * Renders a controller button cap matching Xbox, PlayStation, or Switch
   * hardware glyphs. PlayStation face symbols and menu/view marks are drawn
   * as vector paths so alignment never depends on system font metrics.
   */
  let {
    style,
    button,
    size = "md",
  }: {
    style: GamepadStyle;
    button: GamepadButtonId;
    size?: "sm" | "md";
  } = $props();

  const meta = $derived(GLYPH_STYLES[style][button]);
  const iconPx = $derived(size === "sm" ? 11 : 13);
</script>

<span
  class="gp-glyph"
  class:sm={size === "sm"}
  class:round={meta.shape === "round"}
  class:pill={meta.shape === "pill"}
  aria-hidden="true"
>
  {#if style === "ps" && button === "south"}
    <svg width={iconPx} height={iconPx} viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round">
      <path d="M2.6 2.6L9.4 9.4M9.4 2.6L2.6 9.4" />
    </svg>
  {:else if style === "ps" && button === "east"}
    <svg width={iconPx} height={iconPx} viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.7">
      <circle cx="6" cy="6" r="3.7" />
    </svg>
  {:else if style === "ps" && button === "west"}
    <svg width={iconPx} height={iconPx} viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linejoin="round">
      <rect x="2.6" y="2.6" width="6.8" height="6.8" rx="0.6" />
    </svg>
  {:else if style === "ps" && button === "north"}
    <svg width={iconPx} height={iconPx} viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linejoin="round">
      <path d="M6 2.3L9.7 9.1H2.3Z" />
    </svg>
  {:else if style === "xbox" && button === "start"}
    <svg width={iconPx} height={iconPx} viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round">
      <path d="M2.2 3.3h7.6M2.2 6h7.6M2.2 8.7h7.6" />
    </svg>
  {:else if style === "xbox" && button === "select"}
    <svg width={iconPx} height={iconPx} viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round">
      <rect x="2" y="2.2" width="5.2" height="5.2" rx="0.8" />
      <path d="M4.8 9.8h4.4a.8.8 0 0 0 .8-.8V4.6" />
    </svg>
  {:else if style === "switch" && button === "start"}
    <svg width={iconPx} height={iconPx} viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round">
      <path d="M6 2.5v7M2.5 6h7" />
    </svg>
  {:else if style === "switch" && button === "select"}
    <svg width={iconPx} height={iconPx} viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round">
      <path d="M2.5 6h7" />
    </svg>
  {:else}
    {meta.glyph}
  {/if}
</span>

<style>
  .gp-glyph {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    box-sizing: border-box;
    font-size: 12px;
    font-weight: 600;
    line-height: 1;
    background: var(--field);
    border: 1px solid var(--line);
    color: var(--fg);
    flex: none;
    user-select: none;
  }
  .gp-glyph.round {
    width: 26px;
    height: 26px;
    border-radius: 50%;
  }
  .gp-glyph.pill {
    min-width: 34px;
    height: 24px;
    padding: 0 7px;
    border-radius: 7px;
  }
  .gp-glyph.sm {
    font-size: 10.5px;
  }
  .gp-glyph.sm.round {
    width: 20px;
    height: 20px;
  }
  .gp-glyph.sm.pill {
    min-width: 22px;
    height: 19px;
    padding: 0 5px;
    border-radius: 6px;
  }
</style>
