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
  const label = $derived(
    value === "inherit" && inherit !== undefined
      ? t("跟随全局（{0}）", options.find((o) => o.value === inherit)?.label)
      : (options.find((o) => o.value === value)?.label ?? ""),
  );
</script>

<label class="selw">
  <span class="sel-label">{label}</span>
  <Icon name="chevron-down" size={12} stroke={1.6} />
  <select aria-label={t("超分辨率")} {value} onchange={(event) => onpick(event.currentTarget.value as Filter | "inherit")}>
    {#if inherit !== undefined}<option value="inherit">{t("跟随全局（{0}）", options.find((o) => o.value === inherit)?.label)}</option>{/if}
    {#each options as option (option.value)}<option value={option.value}>{option.label}</option>{/each}
  </select>
</label>

<style>
  .selw {
    position: relative;
    flex: 0 1 auto;
    min-width: 156px;
    max-width: 100%;
    height: 32px;
    padding: 0 10px 0 12px;
    box-sizing: border-box;
    display: inline-flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    border-radius: 8px;
    background: var(--field);
    color: var(--fg);
    font-size: 13px;
    cursor: pointer;
    transition: background-color var(--motion-fast) ease;
  }
  :global([data-panels="cards"]) .selw {
    background: var(--control-fill);
    border-radius: 99px;
    min-width: 0;
    padding-inline: 14px;
    height: 36px;
  }
  .selw:hover {
    background: var(--sel);
  }
  .selw:has(select:focus-visible) {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }
  .sel-label {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .selw :global(svg) {
    flex: 0 0 auto;
    pointer-events: none;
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
  :global(:root[data-device="phone"]) .selw {
    height: 36px;
    font-size: 14px;
  }
</style>
