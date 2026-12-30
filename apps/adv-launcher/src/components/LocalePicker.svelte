<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { profileLabel } from "../lib/windows-tools";
  import type { GameLocale } from "../lib/windows-tools.svelte";
  import SelectFace from "./SelectFace.svelte";

  let { locale }: { locale: GameLocale } = $props();
  const value = $derived(locale.enabled ? locale.profile?.guid ?? locale.guid : "off");
  const label = $derived(t("语言转区（Locale Emulator）"));

  async function pick(select: HTMLSelectElement) {
    const next = select.value;
    select.value = value;
    await locale.select(next);
  }
</script>

<SelectFace>
  <select aria-label={label} title={locale.profile && locale.enabled ? profileLabel(locale.profile) : label}
    {value} disabled={locale.saving} onchange={event => pick(event.currentTarget)}>
    <option value="off">{t("直接启动（不转区）")}</option>
    <option value="">{t("Locale Emulator（默认）")}</option>
    {#each locale.tools.profiles as profile (profile.guid)}
      <option value={profile.guid}>{profileLabel(profile)}</option>
    {/each}
    {#if locale.guid && !locale.profile}
      <option value={locale.guid}>{t("自定义 GUID（{0}）", locale.guid)}</option>
    {/if}
  </select>
</SelectFace>
{#if locale.tools.error}<span role="alert">{locale.tools.error}</span>{/if}

<style>
  select {
    width: 100%;
    min-width: 0;
    min-height: var(--control-height);
    box-sizing: border-box;
    border: 0;
    border-radius: var(--radius-control);
    padding-inline: var(--control-padding);
    background: var(--field);
    color: var(--fg);
    font: inherit;
    font-size: var(--text-body);
    text-overflow: ellipsis;
    cursor: pointer;
  }
  [role="alert"] { color: var(--danger); font-size: var(--text-caption); }
</style>
