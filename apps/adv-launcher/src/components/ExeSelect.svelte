<script lang="ts">
  import ArchTag, { exeOption, type Arch } from "./ArchTag.svelte";
  import Icon from "./Icon.svelte";

  interface Props {
    /** The accessible name, also the title of the launcher's own menu. */
    label: string;
    options: readonly { value: string; label: string; arch: Arch }[];
    value: string;
    onpick: (value: string) => void;
    /** `row` fits a desktop list row, `phone` a phone one and `form` a form row. */
    size?: "row" | "phone" | "form";
  }

  let { label, options, value, onpick, size = "row" }: Props = $props();
  const chosen = $derived(options.find((option) => option.value === value));
</script>

<!-- The chosen program and its width, over a native menu when there are others. -->
<span class="exe-select {size} mono" class:plain={options.length < 2 && size !== "form"}>
  <span class="name">{chosen?.label ?? value}</span>
  <ArchTag arch={chosen?.arch} />
  {#if options.length > 1 || size === "form"}
    <Icon name="chevron-down" size={size === "form" ? 12 : 11} stroke={1.7} />
    <select aria-label={label} {value} onchange={(e) => onpick(e.currentTarget.value)}>
      {#each options as option (option.value)}
        <option value={option.value}>{exeOption(option.label, option.arch)}</option>
      {/each}
    </select>
  {/if}
</span>

<style>
  .exe-select {
    position: relative;
    box-sizing: border-box;
    display: inline-flex;
    align-items: center;
    gap: 7px;
    min-width: 0;
    max-width: 100%;
    height: 26px;
    padding: 0 8px 0 9px;
    border-radius: 7px;
    background: var(--field);
    color: var(--fg);
    font-size: 12px;
  }
  .phone {
    height: 32px;
    padding: 0 9px 0 11px;
    border-radius: 8px;
  }
  .form {
    height: var(--control-height);
    padding: 0 10px 0 11px;
    border-radius: var(--radius-control);
    font-size: var(--text-body);
  }
  .plain {
    height: auto;
    padding: 0;
    background: none;
    color: var(--fg2);
  }
  .name {
    flex: 0 1 auto;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .exe-select:not(.plain):hover {
    background: var(--sel);
  }
  .exe-select:has(select:focus-visible) {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .exe-select :global(svg) {
    flex: none;
    color: var(--fg3);
  }
  select {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    opacity: 0;
    cursor: pointer;
  }
</style>
