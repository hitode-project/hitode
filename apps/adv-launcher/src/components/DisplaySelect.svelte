<script lang="ts" generics="T extends string">
  import { t } from "../lib/i18n.svelte";
  import Icon from "./Icon.svelte";

  let { label, options, value, inherit, disabled = false, onpick }: {
    label: string;
    options: readonly { value: string; label: string }[];
    value: T | "inherit";
    inherit?: T | undefined;
    disabled?: boolean;
    onpick: (value: T | "inherit") => void;
  } = $props();
  function name(choice: string) {
    return t(options.find((o) => o.value === choice)?.label ?? "");
  }
  const inherited = $derived(inherit === undefined ? "" : t("跟随全局（{0}）", name(inherit)));
</script>

<label class="selw">
  <span class="sel-label">
    {#if value === "inherit" && inherit !== undefined}
      <span class="inherited">{inherited}</span>
      <span class="compact">{name(inherit)}<small>{t("跟随全局")}</small></span>
    {:else}
      {name(value)}
    {/if}
  </span>
  <Icon name="chevron-down" size={12} stroke={1.6} />
  <select {disabled} aria-label={label} {value} onchange={(event) => onpick(event.currentTarget.value as T | "inherit")}>
    {#if inherit !== undefined}<option value="inherit">{inherited}</option>{/if}
    {#each options as option (option.value)}<option value={option.value}>{t(option.label)}</option>{/each}
  </select>
</label>

<style>
  .selw {
    position: relative;
    flex: 0 1 auto;
    min-width: 156px;
    max-width: 100%;
    min-height: 32px;
    padding: var(--label-gap) 10px var(--label-gap) 12px;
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
    min-height: 36px;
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
    overflow-wrap: anywhere;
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
    min-height: 36px;
    font-size: 14px;
  }
  .compact { display: none; }
  :global(:is([data-device="phone"], [data-touch]) details.settings-disclosure) .selw {
    flex-basis: 164px;
    width: 100%;
    min-width: 0;
    min-height: 44px;
    margin-inline-start: auto;
    padding: 4px 9px;
    gap: 5px;
    line-height: 1.25;
  }
  :global(:is([data-device="phone"], [data-touch]) details.settings-disclosure) .inherited { display: none; }
  :global(:is([data-device="phone"], [data-touch]) details.settings-disclosure) .compact { display: block; }
  .compact small { display: block; color: var(--fg2); font-size: 12px; }
</style>
