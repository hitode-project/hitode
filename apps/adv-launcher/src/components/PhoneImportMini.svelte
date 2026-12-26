<script lang="ts" generics="T extends string">
  import { segGlide } from "../lib/seg-glide";

  interface Props {
    options: { value: T; label: string }[];
    value: T;
    onpick: (value: T) => void;
    label?: string;
    labelledby?: string;
    mono?: boolean;
    /** Narrower buttons with smaller text, as in the install summary. */
    dense?: boolean;
  }

  let { options, value, onpick, label, labelledby, mono = false, dense = false }: Props = $props();
</script>

<!-- Small segmented control used inside list rows. -->
<div class="mini" class:dense role="group" aria-label={label} aria-labelledby={labelledby} {@attach segGlide}>
  {#each options as o (o.value)}
    <button class:mono class:on={o.value === value} aria-pressed={o.value === value} onclick={() => onpick(o.value)}>{o.label}</button>
  {/each}
</div>

<style>
  .mini {
    isolation: isolate;
    box-sizing: border-box;
    max-width: 100%;
    flex-wrap: wrap;
    flex: 0 0 auto;
    display: inline-flex;
    padding: 2px;
    border-radius: 8px;
    background: var(--field);
    gap: 2px;
  }
  .mini button {
    all: unset;
    position: relative;
    transition: color var(--motion-base) ease;
    box-sizing: border-box;
    height: 32px;
    padding: 0 12px;
    display: grid;
    place-items: center;
    border-radius: 6px;
    font-size: 13px;
    color: var(--fg2);
    cursor: pointer;
    white-space: nowrap;
  }
  .mini.dense button {
    padding: 0 10px;
    font-size: 12px;
  }
  .mini button.mono {
    font-family: var(--font-mono);
  }
  .mini button.on {
    color: var(--fg);
    font-weight: 500;
  }
  .mini button.on::before {
    content: "";
    position: absolute;
    inset: 0;
    z-index: -1;
    border-radius: inherit;
    background: var(--seg-on);
  }
  .mini.dense button.on {
    font-weight: 400;
  }
  .mini button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
</style>
