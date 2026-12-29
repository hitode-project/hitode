<script lang="ts">
  import { expand } from "../lib/transitions";
  import SelectFace from "./SelectFace.svelte";
  import { device } from "../lib/device.svelte";
  import { subtitleSyncFailed } from "../lib/fake-settings";
  import { prefs } from "../lib/prefs.svelte";
  import { sharesSubtitles } from "../lib/subtitle-sync";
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
  const syncLabel = $derived(device.windowsNative ? t("随存档同步词表与字幕设置") : t("随存档同步字幕设置"));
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
      {device.windowsNative ? t("词表与同步") : t("字幕与翻译")}<Icon name={open ? "chevron-down" : "chevron-right"} />
    </button>
  </h2>
  {#if open}
    <div class="editor" transition:expand>
      <fieldset class="sharing" disabled={!prefs.syncSubtitles}>
        {syncLabel}
        <SettingsSwitch touch={device.touch || device.phone} label={syncLabel} checked={sharesSubtitles(prefs.syncSubtitles, setup.subtitles)}
          onchange={sync => setup.subtitles = { ...setup.subtitles, sync }} />
      </fieldset>
      <p>{prefs.syncSubtitles ? t("词条采用较新的修改或删除记录，其他设置仅补全本机未设置的项目。") : t("已在总设置中关闭词表与字幕同步。重新开启后会保留本游戏的选择。")}</p>
      {#if $subtitleSyncFailed}<p role="alert">{t("字幕同步设置未更新，请检查设备存储和词表大小。")}</p>{/if}
      <label class="field input-wrap">
        H-Code
        <input value={code} aria-label="H-Code" placeholder={t("选填")} autocapitalize="none" autocomplete="off"
          spellcheck="false" onchange={event => changeCode(event.currentTarget.value.trim())} />
      </label>
      {#if device.windowsNative}
        <div class="options">
          <label>{t("目标语言")}
            <SelectFace>
              <select value={language} onchange={e => {
                if (!glossary || glossary.save()) language = e.currentTarget.value;
                else e.currentTarget.value = language;
              }}>
                {#each languages as id}<option value={id}>{translationTarget(id).label}</option>{/each}
              </select>
            </SelectFace>
          </label>
          <span>
            {t("编辑全局词表")}
            <SettingsSwitch touch={device.touch || device.phone} label={t("编辑全局词表")} checked={globalTable}
              onchange={value => { if (!glossary || glossary.save()) globalTable = value; }} />
          </span>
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
  fieldset { margin: 0; padding: 0; border: 0; min-width: 0; }
  fieldset:disabled { opacity: .6; }
  /* As the headings of the other sections. */
  h2 { margin: 0; font-size: 12px; font-weight: 500; color: var(--fg3); letter-spacing: 0.06em; }
  .toggle { all: unset; display: flex; align-items: center; justify-content: space-between; width: 100%; min-height: 44px; border-radius: 8px; cursor: pointer; }
  .toggle:hover { color: var(--accent); }
  .toggle:focus-visible { outline: 2px solid var(--accent); }
  .editor { padding-bottom: 10px; font-size: var(--text-body); container-type: inline-size; }
  .sharing, .options, .options > * {
    display: flex;
    align-items: center;
    gap: var(--inline-gap);
  }
  .sharing, .options { justify-content: space-between; }
  .options { flex-wrap: wrap; }
  p { color: var(--fg3); line-height: 1.5; }
  .field { margin-bottom: var(--inline-gap); }
  [role="alert"] { color: var(--danger); }
</style>
