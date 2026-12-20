<script lang="ts">
  import type { Snippet } from "svelte";

  // Mount overlay content on document.body while keeping a non-moving anchor
  // inside the parent tree. Moving a component's own root node out of its host
  // breaks Svelte 5's `remove_effect_dom(start, end)` sibling walk whenever the
  // component has multiple top-level nodes.
  let { children }: { children: Snippet } = $props();

  function teleport(node: HTMLElement) {
    const focused = document.activeElement;
    const keepFocus = focused instanceof HTMLElement && node.contains(focused);
    document.body.appendChild(node);
    if (keepFocus) focused.focus({ preventScroll: true });
    return {
      destroy() {
        node.remove();
      },
    };
  }
</script>

<span class="portal-anchor">
  <div class="portal-root" use:teleport>{@render children()}</div>
</span>

<style>
  .portal-anchor,
  .portal-root {
    display: contents;
  }
</style>
