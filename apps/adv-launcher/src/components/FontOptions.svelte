<script lang="ts">
  import type { GameForm } from "../lib/settings-form.svelte";

  /** The `<option>`s of a font menu: families by where they come from, values `font:<family>`. */
  let { form, value }: { form: GameForm; value: string } = $props();
</script>

{#each form.fontGroups as group (group.label)}
  <optgroup label={group.label}>
    {#each group.names as name (name)}
      <option value="font:{name}" selected={value === `font:${name}`}>{name}</option>
    {/each}
  </optgroup>
{/each}
