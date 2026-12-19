<script lang="ts">
  import { t } from "../lib/i18n.svelte";

  // Cover size of the library grid as a slider over the column counts that
  // fit: right is fewer, larger covers.
  interface Props {
    /** Column counts that fit, fewest first. */
    choices: number[];
    columns: number;
    onpick: (columns: number) => void;
  }

  let { choices, columns, onpick }: Props = $props();

  const last = $derived(choices.length - 1);
  /** Slider stop: 0 is the most columns. */
  const stop = $derived.by(() => {
    const index = choices.indexOf(columns);
    if (index >= 0) return last - index;
    return columns > (choices[last] ?? 0) ? 0 : last;
  });
  const at = (value: number) => (last > 0 ? (value / last) * 100 : 0);
</script>

<div class="size" title={t("{0} 列", columns)}>
  <div class="slider">
    <div class="track">
      <div class="rail"></div>
      <div class="fill" style:width="{at(stop)}%"></div>
      <div class="thumb" style:left="{at(stop)}%"></div>
    </div>
    <input
      type="range" min="0" max={last} step="1" value={stop}
      aria-label={t("封面大小")} aria-valuetext={t("{0} 列", columns)}
      oninput={(e) => onpick(choices[last - Number(e.currentTarget.value)]!)}
    />
  </div>
</div>

<style>
  .size {
    display: flex;
    align-items: center;
    gap: 8px;
    color: var(--fg3);
  }
  .slider {
    position: relative;
    width: 76px;
    height: 28px;
  }
  .track {
    position: absolute;
    inset: 0 7px;
  }
  .rail, .fill {
    position: absolute;
    top: 50%;
    height: 7px;
    margin-top: -3.5px;
    border-radius: 5px;
    background: var(--line);
  }
  .rail { width: 100%; box-shadow: inset 0 0 0 1px var(--line); }
  .fill, .thumb { background: var(--fg3); }
  :global([data-layout="floating"]) :is(.fill, .thumb) { background: var(--accent-fill); }
  .thumb {
    position: absolute;
    top: 50%;
    width: 14px;
    height: 14px;
    margin: -7px 0 0 -7px;
    border-radius: 7px;
    box-shadow: 0 0 0 0.5px rgba(0, 0, 0, 0.12), 0 1px 3px rgba(0, 0, 0, 0.3);
    transition: left 0.2s cubic-bezier(0.2, 0.8, 0.2, 1);
  }
  input {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    margin: 0;
    opacity: 0;
    cursor: pointer;
  }
  .slider:has(input:focus-visible) .thumb {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  @media (prefers-reduced-motion: reduce) {
    .thumb {
      transition: none;
    }
  }
</style>
