<script lang="ts">
  import type { Snippet } from "svelte";

  interface Props {
    children: Snippet;
  }

  let { children }: Props = $props();
</script>

<!-- Translucent bar over the bottom of the scrolling content. -->
<footer>
  {@render children()}
</footer>

<style>
  footer {
    position: absolute;
    left: 0;
    right: 0;
    bottom: 0;
    padding: 14px calc(var(--safe-right) + 20px) max(14px, var(--safe-bottom)) calc(var(--safe-left) + 20px);
    background: var(--bar);
    backdrop-filter: blur(12px);
    -webkit-backdrop-filter: blur(12px);
    display: flex;
  }
  :global([data-layout="floating"]) footer {
    bottom: max(12px, var(--safe-bottom));
    left: calc(16px + var(--safe-left));
    right: calc(16px + var(--safe-right));
    padding: 7px;
    gap: 10px;
    z-index: 2;
    align-items: stretch;
    background: var(--panel);
    border-radius: 99px;
    backdrop-filter: none;
    -webkit-backdrop-filter: none;
    box-shadow: var(--shadow);
  }
  :global([data-layout="floating"]) footer :global(button) {
    height: auto;
    min-height: 52px;
    padding: 8px 15px;
    border-radius: 99px;
    text-align: center;
  }
  :global([data-layout="floating"]) footer :global(.primary:not(:disabled)) { box-shadow: var(--button-shadow); }
  footer :global(.primary) {
    flex: 1;
    height: 48px;
    padding: 0 20px;
    border-radius: 24px;
    font-size: 15px;
  }
  /* The board dims the disabled button rather than greying it. */
  footer :global(.primary:disabled) {
    background: var(--accent-fill);
    color: var(--on-accent);
    opacity: 0.45;
  }
</style>
