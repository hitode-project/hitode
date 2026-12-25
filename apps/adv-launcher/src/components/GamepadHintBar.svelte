<script lang="ts">
  import { onMount } from "svelte";
  import { fly } from "svelte/transition";
  import { t } from "../lib/i18n.svelte";
  import { navButtonsForDevice } from "../lib/gamepad";
  import { gamepad } from "../lib/gamepad.svelte";
  import { nav } from "../lib/nav.svelte";
  import { onOverlayInput } from "../lib/overlay";
  import { motionMs } from "../lib/reduced-motion";
  import { spatialNav } from "../lib/spatial-nav.svelte";
  import GamepadGlyph from "./GamepadGlyph.svelte";

  /**
   * Compact contextual controller legend shown only while navigating launcher
   * UI with a gamepad (`data-input="pad"`). Hides automatically during active
   * gameplay when no overlay owns input.
   */
  let overlayClaims = $state(true);

  onMount(() =>
    onOverlayInput((input) => {
      overlayClaims = input.modal || input.wantsKeyboard;
    }),
  );

  const visible = $derived(spatialNav.active && (nav.route.name !== "game" || overlayClaims));
  const activeDevice = $derived(gamepad.deviceById(spatialNav.activeDeviceId));
  const btns = $derived(navButtonsForDevice(activeDevice));
  const showBack = $derived(nav.canGoBack || spatialNav.inGuestDialog || nav.route.name === "game");
</script>

{#if visible}
  <div class="gamepad-hint-bar" transition:fly={{ y: 12, duration: motionMs("medium") }} aria-hidden="true">
    <span class="hint">
      <GamepadGlyph style={btns.style} button={btns.confirm} size="sm" />
      <span>{t("确认")}</span>
    </span>
    {#if showBack}
      <span class="hint">
        <GamepadGlyph style={btns.style} button={btns.cancel} size="sm" />
        <span>{t("返回")}</span>
      </span>
    {/if}
    {#if spatialNav.hasMore}
      <span class="hint">
        <GamepadGlyph style={btns.style} button={btns.more} size="sm" />
        <span>{t("更多操作")}</span>
      </span>
    {/if}
    {#if spatialNav.hasTabs}
      <span class="hint">
        <span class="pair">
          <GamepadGlyph style={btns.style} button={btns.prev} size="sm" />
          <GamepadGlyph style={btns.style} button={btns.next} size="sm" />
        </span>
        <span>{t("切换标签")}</span>
      </span>
    {/if}
  </div>
{/if}

<style>
  .gamepad-hint-bar {
    position: fixed;
    right: calc(var(--safe-right) + 14px);
    bottom: calc(var(--safe-bottom) + 12px);
    z-index: 950;
    pointer-events: none;
    display: inline-flex;
    align-items: center;
    gap: 12px;
    padding: 6px 12px;
    border-radius: 999px;
    background: var(--pop);
    color: var(--fg2);
    border: 1px solid var(--line);
    box-shadow: 0 8px 24px rgba(0, 0, 0, 0.18), 0 1px 4px rgba(0, 0, 0, 0.08);
    font-size: 12px;
    font-weight: 500;
    line-height: 1;
    white-space: nowrap;
  }
  .hint {
    display: inline-flex;
    align-items: center;
    gap: 5px;
  }
  .pair {
    display: inline-flex;
    align-items: center;
    gap: 3px;
  }
</style>
