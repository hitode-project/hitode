<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import Icon from "./Icon.svelte";
  import type { Filter } from "../lib/prefs.svelte";
  let { value, inherit, onpick }: {
    value: Filter | "inherit";
    inherit?: Filter;
    onpick: (value: Filter | "inherit") => void;
  } = $props();
  const options: { value: Filter; label: string }[] = [
    { value: "off", label: t("关") },
    { value: "anime4k", label: "Anime4K" },
    { value: "cunny", label: "CuNNy" },
    { value: "artcnn", label: "ArtCNN" },
    { value: "k7", label: "k7_modernAnime" },
  ];
</script>

<span class="selw">
  <select aria-label={t("超分辨率")} {value} onchange={(event) => onpick(event.currentTarget.value as Filter | "inherit")}>
    {#if inherit !== undefined}<option value="inherit">{t("跟随全局（{0}）", options.find((o) => o.value === inherit)?.label)}</option>{/if}
    {#each options as option (option.value)}<option value={option.value}>{option.label}</option>{/each}
  </select>
  <Icon name="chevron-down" size={12} stroke={1.6} />
</span>

<style>
  .selw {
    position: relative;
    flex: 0 1 auto;
    min-width: 0;
    max-width: 100%;
    display: inline-flex;
    align-items: center;
  }
  select {
    appearance: none;
    -webkit-appearance: none;
    box-sizing: border-box;
    width: 100%;
    max-width: 100%;
    min-width: 156px;
    height: 32px;
    padding: 0 30px 0 11px;
    border: 0;
    border-radius: 8px;
    background: var(--field);
    color: var(--fg);
    font: inherit;
    font-size: 13px;
    cursor: pointer;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  select:hover {
    background: var(--sel);
  }
  select:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .selw :global(svg) {
    position: absolute;
    right: 10px;
    pointer-events: none;
    color: var(--fg3);
  }
  :global(:root[data-device="phone"]) select {
    height: 36px;
    font-size: 14px;
  }
</style>
