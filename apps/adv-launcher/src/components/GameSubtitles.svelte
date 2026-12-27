<script lang="ts">
  import { device } from "../lib/device.svelte";
  import { subtitleSyncFailed } from "../lib/fake-settings";
  import { nav } from "../lib/nav.svelte";
  import { t } from "../lib/i18n.svelte";
  import type { GameForm } from "../lib/settings-form.svelte";
  import { glossaryTargets, translationConfig, translationTarget } from "../lib/translation";
  import SubtitleGlossary from "./SubtitleGlossary.svelte";
  import SettingsSwitch from "./SettingsSwitch.svelte";
  import Icon from "./Icon.svelte";

  let { form }: { form: GameForm } = $props();
  let open = $state(false);
  let language = $state(translationTarget("auto").id);
  let globalTable = $state(false);
  const languages = $derived(device.windowsNative ? glossaryTargets(language, form.setup.vocabulary) : []);
  let glossary = $state<SubtitleGlossary>();
  function toggle() {
    if (!open || !glossary || glossary.save()) open = !open;
  }
  $effect(() => {
    if (open && glossary?.hasChanges()) return nav.onBack(() => {
      toggle();
      return true;
    });
  });

  const setup = $derived(form.setup);
  const code = $derived(setup.subtitles?.code ?? "");

  function changeCode(value: string) {
    if (value === code) return;
    setup.subtitles = { ...setup.subtitles, code: value, sources: [] };
  }
</script>

<section class="sec">
  <h2>
    <button class="toggle" aria-expanded={open} onclick={toggle}>
      {t("字幕与翻译")}<Icon name={open ? "chevron-down" : "chevron-right"} />
    </button>
  </h2>
  {#if open}
    <div class="editor">
      <div class="sharing">
        {t("随存档同步字幕设置")}
        <SettingsSwitch touch label={t("随存档同步字幕设置")} checked={!!setup.subtitles?.sync}
          onchange={sync => setup.subtitles = { ...setup.subtitles, sync }} />
      </div>
      <p>{t("两端开启后，通过局域网或加密存档仓库合并全局与本游戏词表、H-Code 和来源偏好。词条以较新的修改为准，其他设置以本机为准。")}</p>
      {#if $subtitleSyncFailed}<p role="alert">{t("字幕同步设置未更新，请检查设备存储和词表大小。")}</p>{/if}
      <label class="field input-wrap">
        H-Code
        <input value={code} aria-label="H-Code" placeholder={t("H-Code（可选）")} autocapitalize="none" autocomplete="off"
          spellcheck="false" onchange={event => changeCode(event.currentTarget.value.trim())} />
      </label>
      {#if device.windowsNative}
        <div class="sharing">
          <label>{t("目标语言")}
            <select value={language} onchange={e => {
              if (!glossary || glossary.save()) language = e.currentTarget.value;
              else e.currentTarget.value = language;
            }}>
              {#each languages as id}<option value={id}>{translationTarget(id).label}</option>{/each}
            </select>
          </label>
          <SettingsSwitch touch label={t("编辑全局词表")} checked={globalTable}
            onchange={value => { if (!glossary || glossary.save()) globalTable = value; }} />
          {t("编辑全局词表")}
        </div>
        {#key [language, globalTable].join(":")}
          {#if globalTable}
            <SubtitleGlossary bind:this={glossary} target={translationTarget(language)} />
          {:else}
            <SubtitleGlossary bind:this={glossary} target={translationTarget(language)} game={form.game} gameId={form.game.id} source={form.game.title}
              local={setup.vocabulary?.[language] ?? { terms: "", names: "" }}
              onsave={next => setup.vocabulary = { ...setup.vocabulary, [language]: next }} />
          {/if}
        {/key}
      {:else}
      {#await translationConfig() then config}
        {@const target = translationTarget(config.target)}
        <SubtitleGlossary bind:this={glossary} {target} game={form.game}
          local={setup.vocabulary?.[target.id] ?? { terms: "", names: "" }}
          onsave={next => setup.vocabulary = { ...setup.vocabulary, [target.id]: next }} />
      {:catch}
        <p>{t("无法读写翻译设置。")}</p>
      {/await}
      {/if}
    </div>
  {/if}
</section>

<style>
  /* As the headings of the other sections. */
  h2 { margin: 0; font-size: 12px; font-weight: 500; color: var(--fg3); letter-spacing: 0.06em; }
  .toggle { all: unset; display: flex; align-items: center; justify-content: space-between; width: 100%; min-height: 44px; border-radius: 8px; cursor: pointer; }
  .toggle:hover { color: var(--accent); }
  .toggle:focus-visible { outline: 2px solid var(--accent); }
  .editor { padding-bottom: 10px; font-size: 13px; container-type: inline-size; }
  .sharing { display: flex; align-items: center; justify-content: space-between; gap: 8px; }
  p { color: var(--fg3); line-height: 1.5; }
  .field { margin-bottom: 8px; }
  [role="alert"] { color: var(--danger); }
</style>
