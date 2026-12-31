<script lang="ts">
  import { t } from "../lib/i18n.svelte";
  import { profileLabel } from "../lib/windows-tools";
  import type { GameLocale } from "../lib/windows-tools.svelte";
  import SelectFace from "./SelectFace.svelte";

  let { locale, custom = false, oncustom }: {
    locale: GameLocale;
    custom?: boolean;
    oncustom?: (enabled: boolean) => void;
  } = $props();
  const value = $derived.by(() => {
    if (!locale.enabled) return "off";
    if (custom || (oncustom && locale.guid && !locale.profile)) return "custom";
    return locale.profile?.guid ?? locale.guid;
  });
  const label = $derived(t("语言转区（Locale Emulator）"));

  async function pick(select: HTMLSelectElement) {
    const next = select.value;
    select.value = value;
    if (next === "custom") {
      if (!locale.enabled) await locale.select(locale.guid);
      if (locale.enabled) oncustom?.(true);
    } else {
      oncustom?.(false);
      await locale.select(next);
    }
  }
</script>

{#if locale.tools.path && locale.tools.settings}
  <SelectFace>
    <select aria-label={label} title={locale.profile && locale.enabled ? profileLabel(locale.profile) : label}
      {value} disabled={locale.saving} onchange={event => pick(event.currentTarget)}>
      <option value="off">{t("直接启动（不转区）")}</option>
      <option value="">{t("Locale Emulator（默认）")}</option>
      {#each locale.tools.profiles as profile (profile.guid)}
        <option value={profile.guid}>{profileLabel(profile)}</option>
      {/each}
      {#if oncustom}
        <option value="custom">{t("自定义 GUID…")}</option>
      {:else if locale.guid && !locale.profile}
        <option value={locale.guid}>{t("自定义 GUID（{0}）", locale.guid)}</option>
      {/if}
    </select>
  </SelectFace>
{:else}
  <button class="quiet" disabled={locale.saving || !locale.tools.settings}
    onclick={() => locale.chooseTool()}>{t("选择 LEProc.exe…")}</button>
{/if}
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
