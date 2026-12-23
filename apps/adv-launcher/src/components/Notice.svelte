<script lang="ts">
  import type { Snippet } from "svelte";
  import { t } from "../lib/i18n.svelte";

  /** One line above the library that the player can dismiss. */
  let { children, actions, onclose }: { children: Snippet; actions: Snippet; onclose?: (() => void) | undefined } = $props();
</script>

<div class="notice">
  <span role="status">{@render children()}</span>
  {@render actions()}
  {#if onclose}
    <button class="close" aria-label={t("关闭")} onclick={onclose}>
      <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
        <path d="m4.5 4.5 7 7m0-7-7 7" fill="none" stroke="currentColor" stroke-linecap="round" stroke-width="1.5" />
      </svg>
    </button>
  {/if}
</div>

<style>
  .notice {
    flex: 0 0 auto;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0 12px;
    margin: 8px 20px 0;
    padding: 2px 6px 2px 12px;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: color-mix(in srgb, var(--accent) 5%, var(--bg));
    color: var(--fg);
    font-size: 13px;
  }
  span { flex: 1 1 8em; font-weight: 500; padding: 6px 0; }
  .notice :global(a) { color: var(--accent); font-weight: 500; white-space: nowrap; }
  .notice :global(.action) {
    min-height: 28px;
    padding: 0 12px;
    border: 1px solid var(--accent);
    border-radius: 14px;
    background: var(--accent-fill);
    color: var(--on-accent);
    font: inherit;
    font-size: 12px;
    font-weight: 500;
    white-space: nowrap;
    cursor: pointer;
  }
  .notice :global(.action:hover) { filter: brightness(1.06); }
  .close {
    display: grid;
    place-items: center;
    width: 36px;
    height: 36px;
    padding: 0;
    border: 0;
    border-radius: 6px;
    background: transparent;
    color: var(--fg2);
    cursor: pointer;
  }
  .close:hover { background: var(--line); }
</style>
