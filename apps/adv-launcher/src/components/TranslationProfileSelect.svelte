<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { protocols, type TranslationConfig } from "../lib/translation";
  import Icon from "./Icon.svelte";

  let { config, disabled = false, onpick }: {
    config: TranslationConfig;
    disabled?: boolean;
    onpick: (id: string) => void;
  } = $props();
</script>

<label class="picker">
  <select aria-label={t("翻译提供方")} {disabled} value={config.profileId}
    onchange={(event) => {
      const id = event.currentTarget.value;
      // Only show a new selection after it has been saved successfully.
      event.currentTarget.value = config.profileId;
      if (id !== config.profileId) onpick(id);
    }}>
    {#each config.profiles as profile, index (profile.id)}
      {@const format = protocols.find((p) => p.value === profile.protocol)!}
      {@const sameName = config.profiles[index - 1]?.name === profile.name || config.profiles[index + 1]?.name === profile.name}
      <option value={profile.id}>{sameName ? (index + 1) + ". " : ""}{profile.name} · {format.label}</option>
    {/each}
  </select>
  <Icon name="chevron-down" size={14} />
</label>

<style>
  .picker { display: block; position: relative; width: 100%; min-width: 0; }
  .picker :global(svg) {
    position: absolute;
    top: calc(50% - 7px);
    right: 12px;
    pointer-events: none;
    color: var(--fg3);
  }
  select {
    display: block;
    box-sizing: border-box;
    appearance: none;
    background: var(--field);
    color: var(--fg);
    border: none;
    border-radius: 10px;
    font-size: 14px;
    width: 100%;
    height: 40px;
    padding: 0 34px 0 12px;
    text-overflow: ellipsis;
    cursor: pointer;
  }
  :global([data-panels="cards"]) select { border-radius: 14px; }
  :global([data-device="phone"]) select { height: 44px; }
  select:disabled { opacity: 0.6; cursor: default; }
  select:focus-visible { outline: 2px solid var(--accent); outline-offset: 1px; }
</style>
