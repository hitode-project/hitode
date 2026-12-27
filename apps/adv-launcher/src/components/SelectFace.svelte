<script lang="ts">
  import type { Snippet } from "svelte";
  import Icon from "./Icon.svelte";

  let { children }: { children: Snippet } = $props();
</script>

<span class="select-face">
  {@render children()}
  <Icon name="chevron-down" size={12} stroke={1.6} />
</span>
