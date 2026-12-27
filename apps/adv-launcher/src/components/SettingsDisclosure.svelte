<script lang="ts">
  import { tick, type Snippet } from "svelte";
  import Icon from "./Icon.svelte";

  let { collapsible = true, label, value, children }: {
    collapsible?: boolean;
    label: string;
    value: string;
    children: Snippet;
  } = $props();

  // Defer account lookups until first use, then keep the form state on collapse.
  let mounted = $state(false);
</script>

{#if collapsible}
  <details class="settings-disclosure" ontoggle={async ({ currentTarget }) => {
    if (!currentTarget.open) return;
    mounted = true;
    await tick();
    // Keep the summary under the pointer while its card grows in place.
    if (document.documentElement.dataset.panels !== "cards") currentTarget.scrollIntoView({ block: "nearest" });
  }}>
    <summary tabindex="0">
      <span class="title">{label}</span>
      <span class="value">{value}</span>
      <span class="chevron" aria-hidden="true"><Icon name="chevron-down" size={14} /></span>
    </summary>
    {#if mounted}{@render children()}{/if}
  </details>
{:else}
  {@render children()}
{/if}

<style>
  details { border-bottom: 1px solid var(--line); }
  summary {
    min-height: 52px;
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 14px;
    text-wrap: balance;
    list-style: none;
    cursor: pointer;
  }
  :global([data-device="phone"]) summary { font-size: 15px; }
  summary::-webkit-details-marker { display: none; }
  summary:hover { color: var(--accent); }
  summary:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
  .title { flex: none; max-width: 55%; }
  .value {
    margin-left: auto;
    min-width: 0;
    hyphens: none;
    text-align: right;
    font-size: 13px;
    line-height: 1.4;
    color: var(--fg2);
  }
  .chevron { display: flex; color: var(--fg3); }
  details[open] .chevron { transform: rotate(180deg); }
</style>
